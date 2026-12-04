//! The unified publish job: one request, per-destination validation, a durable
//! state machine, and per-platform daily caps in the scheduler path.
//!
//! Authority: `docs/PUBLISHING-PLATFORM-PLAN.md` §4. The job model is the first
//! slice of the publishing-platform plan, and it exists because every other
//! capability in that plan is a property of a job: caps apply to jobs, slots
//! schedule jobs, analytics read jobs, completion events report jobs.
//!
//! ```text
//! PublishRequest ──validate──▶ Validation ──create──▶ Job ──settle──▶ Job
//! ```
//!
//! Four commitments, each of which exists because its absence is a
//! duplicate-publishing or a silently-dropped-post bug:
//!
//! 1. **One request type.** [`request::PublishRequest`] names its destinations as
//!    a field, validates each one against the capability table, and refuses
//!    rather than truncating, defaulting or downgrading. A request that
//!    validates to nothing is refused as a whole.
//! 2. **A durable state machine.** [`state::Job`] moves only along
//!    [`state::JobState::can_transition_to`], preserves the platform's own error
//!    verbatim, and requires evidence before it reports `published`.
//! 3. **Caps in the scheduler path.** [`caps::evaluate`] answers "may this
//!    destination publish now, and if not when" from the operator's cap and the
//!    ledger's rolling 24-hour count. A cap defers; it never drops.
//! 4. **A ledger that survives a crash and a second process.** [`ledger::JobLedger`]
//!    is one atomic, lock-guarded document that fails closed on corruption.
//!
//! What this crate does NOT do: speak HTTP, hold credentials, render a payload,
//! or publish anything. The provider call is a seam the caller supplies; the
//! payload builders live in `xpst-surface` so the CLI, the MCP tool and the HTTP
//! route serve one document.
//!
//! ```no_run
//! use xpst_jobs::{Content, JobLedger, PublishRequest, PublishTarget, ValidationContext, validate};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let request = PublishRequest::new(
//!     Content::text("hello from a fixture"),
//!     vec![PublishTarget::new("x")],
//! );
//! let validation = validate(&request, &ValidationContext::default());
//! // No capabilities supplied, so the destination is refused as disabled —
//! // never silently accepted.
//! assert!(!validation.is_publishable());
//!
//! let ledger = JobLedger::at(std::path::Path::new("/tmp/xpst-example"));
//! assert!(ledger.jobs()?.is_empty());
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod caps;
pub mod ledger;
pub mod request;
pub mod state;

pub use caps::{effective_cap, evaluate as evaluate_cap, used_in_window, CapDecision, CapRequest};
pub use ledger::{JobLedger, LedgerError, LEDGER_FILE_NAME, LEDGER_VERSION};
pub use request::{
    code, validate, AcceptedTarget, Content, MediaSource, PublishRequest, PublishTarget, Refusal,
    RejectedTarget, Schedule, Validation, ValidationContext,
};
pub use state::{Job, JobState, PlatformError, PublishEvidence, TargetOutcome, TransitionError};
