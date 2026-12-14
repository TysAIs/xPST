//! The tool registry the code owns.
//!
//! Two invariants hold here, and both are tested:
//!
//! 1. The **names and input schemas are the Python registry's**, never
//!    hand-transcribed. They were captured into
//!    `tests/fixtures/python_tool_registry.json` by
//!    `scripts/capture_mcp_tool_registry.py` (removed with the parity harness,
//!    M0.2, so the fixture is frozen); this crate embeds that fixture and
//!    refuses to start if an entry it lists has no Python definition.
//! 2. The **behaviour is stated per tool**. [`Implementation::Ported`] carries
//!    the handler; [`Implementation::Stub`] carries the reason and can only
//!    answer with a typed `not_implemented` error. There is no third state, so
//!    the surface cannot advertise a capability it does not have.
//!
//! Dispatch is a registry lookup, not a match over 47 arms: adding a tool means
//! adding one row to [`ENTRIES`] and (if it is ported) one handler function.

use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{Map, Value};
use thiserror::Error;

use crate::error::ToolError;
use crate::tools::{Handler, ToolContext};

/// Captured from the shipped Python registry; frozen with the Python tree, so a
/// hand edit is the only way to change it (the capture script was removed with
/// the parity harness in M0.2; no regeneration path).
const PYTHON_REGISTRY: &str = include_str!("../tests/fixtures/python_tool_registry.json");

/// Whether a call changes state or can publish to a real account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    ReadOnly,
    Mutating,
}

/// How much of a tool this build actually implements.
#[derive(Debug, Clone, Copy)]
pub enum Implementation {
    Ported {
        handler: Handler,
        render: Render,
    },
    /// A ported tool whose renderer depends on the PAYLOAD, not on the tool.
    ///
    /// `xpst_run` is the only one: its batch payload is `json.dumps(payload,
    /// default=str)` (compact) while its dry-run payload is `json.dumps(...,
    /// indent=2)`, because the shipped handler has two `json.dumps` calls in
    /// two branches. A single `render` cannot describe both, and picking one
    /// would silently re-render the other into a shape an agent's parser has
    /// never seen.
    PortedByPayload {
        handler: Handler,
        render: fn(&Value) -> Render,
    },
    Stub {
        reason: &'static str,
    },
}

/// How a ported tool's payload becomes the `content[0].text` body.
///
/// Python has no single renderer: every handler calls `json.dumps` itself, and
/// the shipped calls differ — `indent=2` for most, compact for
/// `xpst_schedule_list`, `sort_keys=True` only in the generic fallback. The
/// renderer is therefore a property of the tool, not of the server, and it is
/// pinned per row so a ported tool cannot silently re-render its payload into a
/// shape an agent's parser has never seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Render {
    /// `json.dumps(payload, indent=2, default=str)` — insertion order.
    Pretty,
    /// `json.dumps(payload, indent=2, sort_keys=True)` — every level sorted.
    ///
    /// The `xpst_setup_*` handlers are the only ones that sort: they serve the
    /// transaction document, whose key order is a property of the writer, not
    /// of the reader.
    PrettySorted,
    /// `json.dumps(payload, default=str)` — insertion order, compact.
    Compact,
}

/// One row of the surface.
#[derive(Debug)]
pub struct ToolEntry {
    pub name: &'static str,
    pub consent: Consent,
    pub implementation: Implementation,
    spec: ToolSpec,
}

impl ToolEntry {
    pub fn is_ported(&self) -> bool {
        matches!(
            self.implementation,
            Implementation::Ported { .. } | Implementation::PortedByPayload { .. }
        )
    }

    pub fn is_read_only(&self) -> bool {
        self.consent == Consent::ReadOnly
    }

    pub fn stub_reason(&self) -> Option<&'static str> {
        match self.implementation {
            Implementation::Ported { .. } | Implementation::PortedByPayload { .. } => None,
            Implementation::Stub { reason } => Some(reason),
        }
    }

    /// The renderer a ported tool's payload uses; `None` for a stub.
    pub fn render(&self) -> Option<Render> {
        match self.implementation {
            Implementation::Ported { render, .. } => Some(render),
            // A payload-dependent renderer has no single answer; the server
            // asks `render_for` with the payload instead.
            Implementation::PortedByPayload { .. } => None,
            Implementation::Stub { .. } => None,
        }
    }

    /// The renderer for THIS payload, for a tool whose renderer is a function
    /// of what it returned.
    pub fn render_for(&self, payload: &Value) -> Option<Render> {
        match self.implementation {
            Implementation::Ported { render, .. } => Some(render),
            Implementation::PortedByPayload { render, .. } => Some(render(payload)),
            Implementation::Stub { .. } => None,
        }
    }

    /// The Python definition this row serves.
    pub fn spec(&self) -> &ToolSpec {
        &self.spec
    }
}

/// A tool definition exactly as Python serves it.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
}

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("the captured Python registry is unreadable: {0}")]
    Fixture(String),

    #[error("tool {name} is listed by the Rust registry but has no Python definition")]
    MissingPythonDefinition { name: &'static str },

    #[error("tool {name} is listed twice")]
    Duplicate { name: &'static str },

    #[error("tool {name} has a non-object input schema in the Python registry")]
    SchemaNotAnObject { name: &'static str },
}

#[derive(Debug, Deserialize)]
struct CapturedTool {
    name: String,
    description: Option<String>,
    input_schema: Value,
}

/// The surface, in Python's order. Names are `&'static str` here so the parity
/// test can compare them with the Python source without allocating.
const ENTRIES: &[(&str, Consent, Implementation)] = &[
    (
        "xpst_run",
        Consent::Mutating,
        // Two `json.dumps` calls in the shipped handler: the batch payload is
        // compact, the dry-run payload is `indent=2`.
        Implementation::PortedByPayload {
            handler: crate::tools::batch::run,
            render: crate::tools::batch::run_render,
        },
    ),
    (
        "xpst_post",
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::post::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_analytics",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::analytics::run,
            render: Render::Compact,
        },
    ),
    (
        "xpst_cross_post_analytics",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::analytics::cross_post,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_followers",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::followers::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_best_time",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::best_time::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_security_audit",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::security::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_suggest_caption",
        Consent::ReadOnly,
        Implementation::Stub {
            reason: "the caption generator is not a cross-poster concern and was removed from the Rust tree in M0.4",
        },
    ),
    (
        "xpst_generate_ideas",
        Consent::ReadOnly,
        Implementation::Stub {
            reason: "the idea generator is not a cross-poster concern and was removed from the Rust tree in M0.4",
        },
    ),
    (
        "xpst_transcript",
        Consent::ReadOnly,
        Implementation::Stub {
            reason: "transcript lookup belongs to the knowledge base, which was removed from the Rust tree in M0.4",
        },
    ),
    (
        "xpst_search",
        Consent::ReadOnly,
        Implementation::Stub {
            reason: "knowledge-base search was removed from the Rust tree in M0.4",
        },
    ),
    (
        "xpst_activity",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::activity::run,
            render: Render::Compact,
        },
    ),
    (
        "xpst_schedule_list",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::schedule::run,
            render: Render::Compact,
        },
    ),
    (
        "xpst_schedule_add",
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::schedule::add,
            render: Render::Compact,
        },
    ),
    (
        "xpst_schedule_cancel",
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::schedule::cancel,
            render: Render::Compact,
        },
    ),
    (
        "xpst_schedule_pause",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::schedule::pause,
            render: Render::Compact,
        },
    ),
    (
        "xpst_schedule_resume",
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::schedule::resume,
            render: Render::Compact,
        },
    ),
    (
        "xpst_failures_retry",
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::batch::failures_retry,
            render: Render::Compact,
        },
    ),
    (
        "xpst_health",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::health::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_status",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::status::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_rate_limit_status",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::rate_limit::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_backfill",
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::batch::backfill,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_config_show",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::config_show::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_auth_status",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::auth_status::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_byo_app",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::byo_app::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_bio_get",
        Consent::ReadOnly,
        Implementation::Stub {
            reason: "the link-in-bio page is not a cross-poster concern and was removed from the Rust tree in M0.4",
        },
    ),
    (
        "xpst_capabilities",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::capabilities::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_preflight",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::preflight::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_readiness",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::readiness::run,
            render: Render::Compact,
        },
    ),
    (
        "xpst_auth_start",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::auth_start::run,
            render: Render::Compact,
        },
    ),
    (
        "xpst_providers",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::providers::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_disconnect",
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::disconnect::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_delete",
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::delete::run,
            render: Render::Pretty,
        },
    ),
    (
        "messenger_send",
        Consent::Mutating,
        Implementation::Stub {
            reason: "sends through the Meta Graph API",
        },
    ),
    (
        "messenger_set_rules",
        Consent::Mutating,
        Implementation::Stub {
            reason: "the Messenger auto-replier is not a cross-poster and was removed from the Rust tree in M0.4",
        },
    ),
    (
        "xpst_messenger_check_comments",
        Consent::Mutating,
        Implementation::Stub {
            reason: "reads and replies on the Meta Graph API",
        },
    ),
    (
        "kb_add",
        Consent::Mutating,
        Implementation::Stub {
            reason: "the knowledge base was removed from the Rust tree in M0.4",
        },
    ),
    (
        "kb_query",
        Consent::ReadOnly,
        Implementation::Stub {
            reason: "the knowledge base was removed from the Rust tree in M0.4",
        },
    ),
    (
        "kb_organize",
        Consent::Mutating,
        Implementation::Stub {
            reason: "the knowledge base was removed from the Rust tree in M0.4",
        },
    ),
    (
        "kb_areas",
        Consent::ReadOnly,
        Implementation::Stub {
            reason: "the knowledge base was removed from the Rust tree in M0.4",
        },
    ),
    (
        "xpst_setup_start",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::setup::start,
            render: Render::PrettySorted,
        },
    ),
    (
        "xpst_setup_status",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::setup::status,
            render: Render::PrettySorted,
        },
    ),
    (
        "xpst_setup_resume",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::setup::resume,
            render: Render::PrettySorted,
        },
    ),
    (
        "xpst_setup_reset",
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::setup::reset,
            render: Render::PrettySorted,
        },
    ),
    (
        "xpst_stream",
        Consent::ReadOnly,
        Implementation::Stub {
            reason: "live-stream relay is not a cross-poster concern and was removed from the Rust tree in M0.4",
        },
    ),
    (
        "xpst_chat",
        Consent::ReadOnly,
        Implementation::Stub {
            reason: "live-chat ingest is not a cross-poster concern and was removed from the Rust tree in M0.4",
        },
    ),
    (
        "xpst_publish_job",
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::publish_job::run,
            render: Render::Pretty,
        },
    ),
];

/// A built registry: every entry paired with the Python definition it serves.
#[derive(Debug)]
pub struct Registry {
    entries: Vec<ToolEntry>,
}

impl Registry {
    pub fn build() -> Result<Self, RegistryError> {
        let captured: Vec<CapturedTool> = serde_json::from_str(PYTHON_REGISTRY)
            .map_err(|err| RegistryError::Fixture(err.to_string()))?;

        let mut entries: Vec<ToolEntry> = Vec::with_capacity(ENTRIES.len());
        for (name, consent, implementation) in ENTRIES {
            if entries.iter().any(|entry| entry.name == *name) {
                return Err(RegistryError::Duplicate { name });
            }
            let tool = captured
                .iter()
                .find(|tool| tool.name == *name)
                .ok_or(RegistryError::MissingPythonDefinition { name })?;
            let input_schema = tool
                .input_schema
                .as_object()
                .cloned()
                .ok_or(RegistryError::SchemaNotAnObject { name })?;
            entries.push(ToolEntry {
                name,
                consent: *consent,
                implementation: *implementation,
                spec: ToolSpec {
                    name: tool.name.clone(),
                    description: tool.description.clone().unwrap_or_default(),
                    input_schema,
                },
            });
        }
        Ok(Self { entries })
    }

    pub fn entries(&self) -> &[ToolEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&ToolEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    pub fn ported_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.is_ported())
            .count()
    }

    pub fn stub_count(&self) -> usize {
        self.entries.len() - self.ported_count()
    }

    /// The MCP `tools/list` payload, built from the registry rows.
    pub fn tools(&self) -> Vec<rmcp::model::Tool> {
        self.entries
            .iter()
            .map(|entry| {
                rmcp::model::Tool::new(
                    entry.name,
                    entry.spec.description.clone(),
                    entry.spec.input_schema.clone(),
                )
            })
            .collect()
    }

    /// Route one call. Ported tools execute; stubs answer with a typed
    /// `not_implemented`; unknown names are told they are unknown.
    pub fn dispatch(
        &self,
        ctx: &ToolContext,
        name: &str,
        arguments: &Value,
    ) -> Result<Value, ToolError> {
        let entry = self.get(name).ok_or_else(|| ToolError::UnknownTool {
            name: name.to_string(),
        })?;
        match entry.implementation {
            Implementation::Ported { handler, .. }
            | Implementation::PortedByPayload { handler, .. } => handler(ctx, arguments),
            Implementation::Stub { reason } => Err(ToolError::NotImplemented {
                tool: entry.name,
                reason,
            }),
        }
    }
}

/// The process-wide registry. A build failure is a programming error (a row
/// with no Python definition), so it panics with the offending name instead of
/// silently serving a shorter surface.
pub fn registry() -> &'static Registry {
    static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
        Registry::build().unwrap_or_else(|err| panic!("invalid MCP tool registry: {err}"))
    });
    &REGISTRY
}
