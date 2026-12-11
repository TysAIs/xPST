//! Typed tool failures.
//!
//! A tool that cannot answer says so in a machine-readable way instead of
//! returning a plausible empty payload. `code` is the stable string an agent
//! can branch on; the human sentence is for the caller's log.

use serde_json::{json, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ToolError {
    /// The caller asked for a tool this server does not serve.
    ///
    /// The sentence is Python's (`Unknown tool: <name>`), because the wire body
    /// of an error is the `Display` text.
    #[error("Unknown tool: {name}")]
    UnknownTool { name: String },

    /// The name is part of the surface (so `tools/list` is honest) but the
    /// behaviour is not ported yet. Never reported as success.
    #[error("{tool} is not implemented yet: {reason}")]
    NotImplemented {
        tool: &'static str,
        reason: &'static str,
    },

    /// The local file this tool reads is missing. Not an error in the state
    /// machine sense, but the tool cannot answer without inventing data.
    #[error("{kind} not found at {path}")]
    NotFound { kind: &'static str, path: String },

    /// A local file exists but cannot be understood.
    #[error("cannot read {kind} at {path}: {detail}")]
    Malformed {
        kind: &'static str,
        path: String,
        detail: String,
    },

    /// Arguments that reached a handler did not satisfy its schema.
    #[error("invalid arguments for {tool}: {detail}")]
    InvalidArguments { tool: &'static str, detail: String },

    /// A handler raised, the way a Python tool handler raises.
    ///
    /// The wire body is `Error: <message>` — Python's `handle_call_tool`
    /// catches every exception and serves `f"Error: {str(e)}"`, so the message
    /// here is the Python exception's own text, not a Rust sentence.
    #[error("Error: {message}")]
    Handler { message: String },

    /// A handler that answered with its own error document instead of raising.
    ///
    /// Some Python handlers build a `CallToolResult(isError=True, ...)` with a
    /// sentence of their own (`xpst_transcript`'s `Invalid video_id: ...`), so
    /// the wire body has no `Error: ` prefix. The message is served verbatim.
    #[error("{message}")]
    Reported { message: String },

    /// A batch tool's source could not be ASKED for candidates.
    ///
    /// The shipped `fetch_new_videos` swallows the exception and returns `[]`,
    /// so a dead source used to look like an empty cycle (issue #296). The batch
    /// tools report it instead — and as a STRUCTURED failure, not a bare
    /// sentence: an agent has to be able to tell "the source is broken" from
    /// "there was nothing new", and to branch on which source and why.
    ///
    /// The wire body is the JSON document (`isError: true`), so the discriminant
    /// survives the transport; `Display` renders the same document, which is what
    /// a caller that only reads text sees.
    // The field is `source_name`, not `source`: `thiserror` treats a field
    // literally named `source` as the error's cause and demands `StdError`.
    #[error("{}", source_failure_document(source_name, error))]
    SourceFailed { source_name: String, error: String },

    /// Refused by the consent tier, not by the tool.
    #[error("{message}")]
    ConsentDenied { tool: String, message: String },
}

/// The document a [`ToolError::SourceFailed`] serves.
///
/// `code` is the stable string an agent branches on; `source` and `error` say
/// which source and why. The shape mirrors the batch payloads (`ok`/`status`/
/// `error`) so one parser reads both.
fn source_failure_document(source_name: &str, error: &str) -> String {
    json!({
        "ok": false,
        "status": "source_failed",
        "error": {
            "code": SOURCE_FAILED,
            "source": source_name,
            "message": format!("{source_name} source failed: {error}"),
        },
    })
    .to_string()
}

/// The error code a source failure carries.
pub const SOURCE_FAILED: &str = "SOURCE_FAILED";

impl ToolError {
    /// Stable, machine-readable discriminant.
    pub fn code(&self) -> &'static str {
        match self {
            ToolError::UnknownTool { .. } => "unknown_tool",
            ToolError::NotImplemented { .. } => "not_implemented",
            ToolError::NotFound { .. } => "not_found",
            ToolError::Malformed { .. } => "malformed_store",
            ToolError::InvalidArguments { .. } => "invalid_arguments",
            ToolError::Handler { .. } => "handler_error",
            ToolError::Reported { .. } => "reported_error",
            ToolError::SourceFailed { .. } => SOURCE_FAILED,
            ToolError::ConsentDenied { .. } => "consent_denied",
        }
    }

    /// The tool this failure belongs to, when the error knows it.
    pub fn tool(&self) -> Option<&str> {
        match self {
            ToolError::UnknownTool { name } => Some(name),
            ToolError::NotImplemented { tool, .. } => Some(tool),
            ToolError::InvalidArguments { tool, .. } => Some(tool),
            ToolError::ConsentDenied { tool, .. } => Some(tool),
            ToolError::NotFound { .. }
            | ToolError::Malformed { .. }
            | ToolError::Handler { .. }
            | ToolError::Reported { .. }
            | ToolError::SourceFailed { .. } => None,
        }
    }

    /// A structured view of the failure, for tests and logs.
    ///
    /// This is *not* the wire body: an MCP caller receives [`Display`] as plain
    /// text with `isError: true`, which is what the Python server serves. The
    /// JSON form exists so a test can assert the discriminant without parsing
    /// prose.
    pub fn to_payload(&self) -> Value {
        json!({
            "ok": false,
            "error": self.code(),
            "tool": self.tool(),
            "detail": self.to_string(),
        })
    }
}
