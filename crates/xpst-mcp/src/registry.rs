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
///
/// The tier is a property of the TOOL, and it is decided by what the handler
/// actually does — not by what the Python registry happened to list. A tool that
/// writes to disk is gated even when Python left it out of `_MUTATING_TOOLS`,
/// because `XPST_MCP_READONLY=1` is a promise that the server cannot change the
/// operator's profile, and a tool that rewrites `config.yaml` breaks it whether
/// or not the write reaches a platform.
///
/// Deliberately NOT `PartialEq`: the per-call variant carries a function
/// pointer, and comparing those is meaningless (the compiler warns about it).
/// Match on the variant instead.
#[derive(Debug, Clone, Copy)]
pub enum Consent {
    /// Never gated: every call only reads. A read that cannot answer is an
    /// error, never a write.
    ReadOnly,
    /// Gated on every call, whatever the arguments.
    Mutating,
    /// Gated per CALL: the predicate says whether THIS call only reads.
    ///
    /// The predicate is the tool's own reading of its arguments — the same field
    /// the handler branches on (`action` for `xpst_publish_job`, `dry_run` for
    /// the publishing tools, `platform`/`app_id`/`clear` for `xpst_byo_app`) — so
    /// the guard cannot disagree with the handler about what a call does.
    ///
    /// Fail-closed is the point: a predicate returns `true` only for the shapes
    /// it positively recognises, so an absent, unrecognised or mistyped argument
    /// is gated and cannot become a read bypass.
    ReadOnlyWhen(fn(&Value) -> bool),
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
        matches!(self.consent, Consent::ReadOnly)
    }

    /// True when this call of the tool only reads.
    ///
    /// The predicate is the tool's own reading of its arguments — no trimming,
    /// no defaulting. A non-boolean, empty or absent value is NOT a read (a
    /// handler may default an absent argument to a read, but the guard must not
    /// infer one from a missing field), and anything outside the tool's read
    /// allowlist — including a value the schema would reject — is gated.
    pub fn is_read_only_call(&self, arguments: &Value) -> bool {
        match self.consent {
            Consent::ReadOnly => true,
            Consent::Mutating => false,
            Consent::ReadOnlyWhen(predicate) => predicate(arguments),
        }
    }

    /// The read-action names this row declares, or an empty slice when it is
    /// not tiered per call.
    ///
    /// Documentation and the parity test read this; the guard uses the
    /// predicate. See [`READ_ONLY_ACTION_NAMES`].
    pub fn read_actions(&self) -> &'static [&'static str] {
        if !matches!(self.consent, Consent::ReadOnlyWhen(_)) {
            return &[];
        }
        READ_ONLY_ACTION_NAMES
            .iter()
            .find(|(tool, _)| *tool == self.name)
            .map(|(_, actions)| *actions)
            .unwrap_or(&[])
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

/// `dry_run: true` — the publishing tools' read half.
///
/// Only a literal JSON `true` counts. The handlers read `dry_run` with
/// `as_bool().unwrap_or(false)`, so `"true"`, `1` and `null` all mean a LIVE
/// call; treating them as reads would let a caller bypass the gate by sending a
/// truthy string.
fn is_dry_run(arguments: &Value) -> bool {
    arguments.get("dry_run").and_then(Value::as_bool) == Some(true)
}

/// `xpst_analytics`'s read half: `live: false`.
///
/// The handler reads `live` with `truthy()`, so a falsy value (absent, `false`,
/// `0`, `""`, `null`) is the recorded report and a truthy one is a live
/// collection. The predicate mirrors that exactly, so the guard and the handler
/// cannot disagree about which half a call is.
fn is_recorded_analytics(arguments: &Value) -> bool {
    !truthy(arguments.get("live"))
}

/// `xpst_publish_job`'s read actions: `status` and `list`.
///
/// The handler defaults an ABSENT action to `status`, but the guard must not
/// infer a read from a missing field, so an absent action stays gated.
fn is_publish_job_read(arguments: &Value) -> bool {
    matches!(
        arguments.get("action").and_then(Value::as_str),
        Some("status" | "list")
    )
}

/// `xpst_byo_app`'s read half: a status read.
///
/// The handler branches on `platform` first (absent/empty is the whole-platform
/// status), then on `clear`, then on `app_id`/`app_secret`. A call is a read only
/// when it names a platform and asks for none of the three writers — the same
/// order the handler uses, so the guard cannot classify a call the handler would
/// write.
fn is_byo_read(arguments: &Value) -> bool {
    let platform = arguments
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if platform.is_empty() {
        // The whole-platform status read.
        return true;
    }
    !truthy(arguments.get("clear"))
        && !truthy(arguments.get("app_id"))
        && !truthy(arguments.get("app_secret"))
}

/// Python truthiness for a JSON argument: `""`, `0`, `false`, `null`, `[]` and
/// `{}` are all falsy, and an absent key is `None`.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// The read-action names each per-call tool declares, for the parity test and
/// the generated docs.
///
/// The guard does not read this table — it calls the row's predicate, which is
/// the tool's own reading of its arguments. This table is the *documented*
/// vocabulary, and `tests/parity.rs` asserts it against the Python
/// `_READ_ONLY_ACTIONS` so a tool that gains or loses a read action on one side
/// fails there instead of silently diverging.
///
/// `xpst_byo_app`, the publishing tools and `xpst_analytics` are tiered per call
/// in this build but are NOT in Python's `_READ_ONLY_ACTIONS` (Python gates them
/// by name or not at all), so they are absent here: the parity test compares only
/// the tools both sides tier per call.
pub const READ_ONLY_ACTION_NAMES: &[(&str, &[&str])] = &[("xpst_publish_job", &["status", "list"])];

/// The surface, in Python's order. Names are `&'static str` here so the parity
/// test can compare them with the Python source without allocating.
const ENTRIES: &[(&str, Consent, Implementation)] = &[
    (
        "xpst_run",
        // `dry_run: true` fetches and plans without publishing; a live run
        // publishes to real accounts. Tiered per call so a dry run stays
        // available under `XPST_MCP_READONLY=1` — the shipped handler's own
        // contract ("`dry_run` is always allowed").
        Consent::ReadOnlyWhen(is_dry_run),
        // Two `json.dumps` calls in the shipped handler: the batch payload is
        // compact, the dry-run payload is `indent=2`.
        Implementation::PortedByPayload {
            handler: crate::tools::batch::run,
            render: crate::tools::batch::run_render,
        },
    ),
    (
        "xpst_post",
        // `dry_run: true` is the shipped handler's plan document and contacts
        // nothing; a live post publishes to real accounts.
        Consent::ReadOnlyWhen(is_dry_run),
        Implementation::Ported {
            handler: crate::tools::post::run,
            render: Render::Pretty,
        },
    ),
    (
        "xpst_analytics",
        // `live: false` reads the ledger; `live: true` runs a real collection
        // against every platform API (a network write of snapshots). The Rust
        // handler answers `not_implemented` for the live half, but the tier is a
        // property of the tool, so the live call is gated rather than left to a
        // handler that could grow the behaviour later.
        Consent::ReadOnlyWhen(is_recorded_analytics),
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
        // Writes `schedule.paused.json` — a real file in the operator's profile.
        // Python leaves it out of `_MUTATING_TOOLS` on the reasoning that
        // "stopping posts is always safe", which is true of the POSTING effect
        // and false of the WRITE: under `XPST_MCP_READONLY=1` an agent could
        // still create a marker file, and a later `xpst_schedule_resume` (which
        // IS gated) would then be the only way back. Gated here because the
        // contract is "read-only mode confines writes", not "read-only mode
        // confines posts".
        Consent::Mutating,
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
        // `dry_run: true` is the side-effect-free plan; a live retry re-uploads
        // to a real destination.
        Consent::ReadOnlyWhen(is_dry_run),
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
        // `dry_run: true` is the shipped handler's own plan document and
        // contacts nothing; a live backfill re-posts to real accounts.
        Consent::ReadOnlyWhen(is_dry_run),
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
        // A status read is free; `app_id`/`app_secret`/`clear` write the
        // encrypted credential store AND rewrite `config.yaml`. Python leaves
        // the tool out of `_MUTATING_TOOLS` because the write never reaches a
        // platform account, which is the wrong test for a read-only mode: the
        // operator's profile is exactly what `XPST_MCP_READONLY=1` protects.
        // Tiered per call so the status read stays available under it.
        Consent::ReadOnlyWhen(is_byo_read),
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
        // `dry_run: true` contacts nothing and writes nothing; a live delete
        // removes real posts.
        Consent::ReadOnlyWhen(is_dry_run),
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
        // Writes `setup_transaction.json`. Python's carve-out ("first-run setup
        // happens before an operator opts into mutations") is about the POSTING
        // consent, not about a read-only server: an operator who set
        // `XPST_MCP_READONLY=1` asked for a server that cannot write, and a
        // transaction file is a write.
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::setup::start,
            render: Render::PrettySorted,
        },
    ),
    (
        "xpst_setup_status",
        // The one setup tool that only reads: `status()` never creates a
        // transaction, so it stays available under `XPST_MCP_READONLY=1`.
        Consent::ReadOnly,
        Implementation::Ported {
            handler: crate::tools::setup::status,
            render: Render::PrettySorted,
        },
    ),
    (
        "xpst_setup_resume",
        // Writes `setup_transaction.json` (and may restore a recovery copy).
        Consent::Mutating,
        Implementation::Ported {
            handler: crate::tools::setup::resume,
            render: Render::PrettySorted,
        },
    ),
    (
        "xpst_setup_reset",
        // Deletes `setup_transaction.json` and every recovery copy.
        Consent::Mutating,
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
        // `create` queues real content and `cancel` changes what will go out;
        // `status` and `list` read the local job ledger and are free — including
        // under `XPST_MCP_READONLY`, whose contract is "no writes", not "no
        // reads". An absent or unrecognised action is gated (fail-closed).
        Consent::ReadOnlyWhen(is_publish_job_read),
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
