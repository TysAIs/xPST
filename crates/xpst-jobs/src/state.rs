//! The job state machine: the legal transitions, and the record they move.
//!
//! ```text
//! queued ──► scheduled ──► publishing ──► published
//!    │            │             │
//!    │            │             └──► failed   (platform error preserved)
//!    │            └──► cancelled
//!    └──► cancelled
//! ```
//!
//! Four rules are contract, not implementation detail:
//!
//! * **A transition is checked, not assumed.** [`JobState::can_transition_to`] is
//!   the only way a state changes, and an illegal move is an error rather than a
//!   silent overwrite. A job cannot go from `published` back to `publishing`, so
//!   a retry cannot double-post.
//! * **`failed` preserves the platform's own error.** [`PlatformError`] carries
//!   the destination, the platform's code and its message verbatim. A failure a
//!   human cannot read is a failure they will retry blindly.
//! * **`published` requires evidence.** [`PublishEvidence`] is a destination id
//!   or an explicit `submitted_unconfirmed` marker. A job is never `published`
//!   on the strength of "the call returned".
//! * **`publishing` is honest about a crash.** A process that dies between the
//!   provider call and the state write leaves the job `publishing`, which means
//!   "outcome unknown". It is never reset to `queued`; the reconcile path
//!   resolves it before any retry.
//!
//! The record is a plain serialisable document so the store can write it and a
//! surface can serve it without a second projection.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::request::{AcceptedTarget, PublishRequest};

/// The lifecycle state of one job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Created and validated; waiting for the scheduler to pick it up.
    Queued,
    /// Waiting for a specific instant (a scheduled post, or a cap deferral).
    Scheduled,
    /// A publisher holds the job and is calling the destination.
    Publishing,
    /// Every target settled with evidence.
    Published,
    /// At least one target failed; the platform error is preserved.
    Failed,
    /// Cancelled before it settled. Terminal.
    Cancelled,
}

impl JobState {
    /// The stable id used in the record, the payload and the event log.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Scheduled => "scheduled",
            Self::Publishing => "publishing",
            Self::Published => "published",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parse a persisted id. Unknown ids are a caller error, never a default.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        [
            Self::Queued,
            Self::Scheduled,
            Self::Publishing,
            Self::Published,
            Self::Failed,
            Self::Cancelled,
        ]
        .into_iter()
        .find(|state| state.as_str() == id)
    }

    /// A terminal state never leaves itself.
    ///
    /// `Failed` is NOT terminal: a failed job is retryable (see
    /// [`Self::can_transition_to`]). Only a published or cancelled job is done.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Published | Self::Cancelled)
    }

    /// Whether `self → next` is a legal move.
    ///
    /// The table is the whole contract; a caller that wants a new edge adds it
    /// here and to the tests, which is the point.
    ///
    /// `Failed` is deliberately NOT terminal: a failed job is retryable, and a
    /// retry re-enters `publishing` for the destinations that did not settle.
    /// `Published` and `Cancelled` are terminal — a published job must never
    /// re-enter `publishing`, because that is exactly how a retry double-posts.
    #[must_use]
    pub const fn can_transition_to(self, next: Self) -> bool {
        match self {
            // A queued job may be scheduled, claimed for publishing, or
            // cancelled. It may not jump straight to a terminal outcome.
            Self::Queued => matches!(next, Self::Scheduled | Self::Publishing | Self::Cancelled),
            // A scheduled job may be claimed when its instant arrives, pushed
            // back to a later instant (a cap deferral), or cancelled.
            Self::Scheduled => matches!(next, Self::Scheduled | Self::Publishing | Self::Cancelled),
            // A publishing job settles. It may also be pushed back to
            // `scheduled` when the cap defers it before any provider call.
            Self::Publishing => matches!(
                next,
                Self::Published | Self::Failed | Self::Scheduled | Self::Cancelled
            ),
            // A failed job is retryable: the destinations that did not settle
            // are published on a later pass. A retry that succeeds settles
            // straight to `published` (the failure is resolved, not re-entered),
            // and one that fails again stays `failed`. It may also be abandoned.
            Self::Failed => matches!(next, Self::Publishing | Self::Published | Self::Cancelled),
            // Terminal.
            Self::Published | Self::Cancelled => false,
        }
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An illegal transition.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a job in state `{from}` cannot move to `{to}`")]
pub struct TransitionError {
    pub from: JobState,
    pub to: JobState,
}

/// The platform's own error, preserved verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformError {
    /// The destination that produced it.
    pub destination: String,
    /// The platform's error code, when it sent one (`RATE_LIMITED`, `190`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The platform's message, verbatim. Never rewritten, never truncated.
    pub message: String,
    /// Whether a retry could plausibly succeed. A rate limit is retryable; a
    /// rejected credential is not.
    pub retryable: bool,
}

impl PlatformError {
    #[must_use]
    pub fn new(
        destination: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            destination: destination.into(),
            code: None,
            message: message.into(),
            retryable,
        }
    }

    #[must_use]
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }
}

/// What proves a destination published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PublishEvidence {
    /// The platform returned an id for the post.
    Published {
        destination: String,
        post_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// The request was sent and the reply was lost. The post MAY be live; the
    /// job records that honestly instead of guessing either way.
    SubmittedUnconfirmed { destination: String, detail: String },
}

impl PublishEvidence {
    #[must_use]
    pub fn destination(&self) -> &str {
        match self {
            Self::Published { destination, .. }
            | Self::SubmittedUnconfirmed { destination, .. } => destination,
        }
    }

    /// True only for a confirmed publish with an id.
    #[must_use]
    pub fn is_confirmed(&self) -> bool {
        matches!(self, Self::Published { .. })
    }
}

/// One destination's settled outcome inside a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetOutcome {
    pub destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<PublishEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PlatformError>,
    /// When this outcome settled, on the caller's clock. The daily-cap ledger
    /// counts confirmed publishes by this instant, so it is part of the record
    /// rather than derived from `updated_ms` (which a later transition moves).
    pub settled_ms: i64,
}

impl TargetOutcome {
    #[must_use]
    pub fn published(evidence: PublishEvidence, settled_ms: i64) -> Self {
        Self {
            destination: evidence.destination().to_string(),
            evidence: Some(evidence),
            error: None,
            settled_ms,
        }
    }

    #[must_use]
    pub fn failed(error: PlatformError, settled_ms: i64) -> Self {
        Self {
            destination: error.destination.clone(),
            evidence: None,
            error: Some(error),
            settled_ms,
        }
    }

    /// Settled means "has an outcome a caller can act on".
    #[must_use]
    pub fn is_settled(&self) -> bool {
        self.evidence.is_some() || self.error.is_some()
    }

    /// True when this outcome spent one unit of the destination's daily cap.
    ///
    /// An unconfirmed publish counts: the post MAY be live, so counting it is
    /// the conservative side, and a cap that under-counts is the one that gets
    /// an account limited.
    #[must_use]
    pub fn counts_against_cap(&self) -> bool {
        self.evidence.is_some()
    }
}

/// One durable publish job.
///
/// `id` is a v4 UUID string so a caller can name a job it created without a
/// round trip, and `created_ms` / `updated_ms` are the caller's clock — the
/// engine never reads the wall clock inside this crate, so a test can pin time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub state: JobState,
    pub request: PublishRequest,
    /// The targets that passed validation, frozen at creation. A job publishes
    /// exactly what was validated, never a re-resolution of live config.
    pub accepted: Vec<AcceptedTarget>,
    /// Per-destination settled outcomes, in the order they settled.
    #[serde(default)]
    pub outcomes: Vec<TargetOutcome>,
    /// The instant the job is next eligible to publish, when it is waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_for_ms: Option<i64>,
    /// Why the job is waiting, when it is (`daily cap`, `cooldown`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_reason: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl Job {
    /// Create a job from a validated request.
    ///
    /// The caller must have validated first; `accepted` is the validation's
    /// accepted list, so a job can never carry a target that was refused.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        request: PublishRequest,
        accepted: Vec<AcceptedTarget>,
        now_ms: i64,
    ) -> Self {
        Self {
            id: id.into(),
            state: JobState::Queued,
            request,
            accepted,
            outcomes: Vec::new(),
            scheduled_for_ms: None,
            wait_reason: None,
            created_ms: now_ms,
            updated_ms: now_ms,
        }
    }

    /// Move to `next`, or fail with the illegal transition.
    ///
    /// `now_ms` stamps `updated_ms`; the caller owns the clock.
    pub fn transition(&mut self, next: JobState, now_ms: i64) -> Result<(), TransitionError> {
        if !self.state.can_transition_to(next) {
            return Err(TransitionError {
                from: self.state,
                to: next,
            });
        }
        self.state = next;
        self.updated_ms = now_ms;
        Ok(())
    }

    /// Record a settled outcome and move the job to its resulting state.
    ///
    /// The resulting state is derived, never chosen by the caller: every target
    /// settled with evidence is `published`, any failure is `failed`, and a mix
    /// is `failed` (a partial publish is not a success). A job with unsettled
    /// targets stays `publishing`.
    ///
    /// A destination that already settled with **evidence** is never overwritten
    /// by a later outcome: a confirmed publish is a fact, and replacing it with a
    /// failure would make a retry re-post content that is already live. A
    /// destination that settled with an *error* is replaceable, which is what
    /// makes a retry possible.
    pub fn settle(&mut self, outcome: TargetOutcome, now_ms: i64) -> Result<(), TransitionError> {
        if let Some(existing) = self
            .outcomes
            .iter()
            .find(|row| row.destination == outcome.destination)
        {
            if existing.evidence.is_some() {
                // Already published: the fact stands, and the job's state is
                // recomputed from it rather than from the new attempt.
                self.updated_ms = now_ms;
                return Ok(());
            }
            self.outcomes
                .retain(|row| row.destination != outcome.destination);
        }
        self.outcomes.push(outcome);
        self.updated_ms = now_ms;

        let next = self.derived_state();
        if next != self.state {
            self.transition(next, now_ms)?;
        }
        Ok(())
    }

    /// The state the recorded outcomes imply.
    #[must_use]
    pub fn derived_state(&self) -> JobState {
        if self.state == JobState::Cancelled {
            return JobState::Cancelled;
        }
        let settled = self.outcomes.iter().filter(|row| row.is_settled()).count();
        let failed = self.outcomes.iter().any(|row| row.error.is_some());
        if failed {
            return JobState::Failed;
        }
        if settled >= self.accepted.len() && !self.accepted.is_empty() {
            return JobState::Published;
        }
        JobState::Publishing
    }

    /// The destinations still to publish: accepted, with no settled outcome.
    #[must_use]
    pub fn pending_destinations(&self) -> Vec<&str> {
        self.accepted
            .iter()
            .map(|target| target.destination.as_str())
            .filter(|destination| {
                !self
                    .outcomes
                    .iter()
                    .any(|row| row.destination == *destination && row.is_settled())
            })
            .collect()
    }

    /// Every platform error the job recorded, in settle order.
    #[must_use]
    pub fn errors(&self) -> Vec<&PlatformError> {
        self.outcomes
            .iter()
            .filter_map(|row| row.error.as_ref())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::{Content, PublishTarget};

    fn job() -> Job {
        let request = PublishRequest::new(
            Content::text("hello"),
            vec![PublishTarget::new("x"), PublishTarget::new("bluesky")],
        );
        let accepted = vec![
            AcceptedTarget {
                destination: "x".into(),
                caption: "hello".into(),
                visibility: None,
                route: "api".into(),
                advisories: Vec::new(),
            },
            AcceptedTarget {
                destination: "bluesky".into(),
                caption: "hello".into(),
                visibility: None,
                route: "api".into(),
                advisories: Vec::new(),
            },
        ];
        Job::new("job-1", request, accepted, 1_000)
    }

    #[test]
    fn the_transition_table_is_exactly_the_documented_one() {
        use JobState::*;
        let legal = [
            (Queued, Scheduled),
            (Queued, Publishing),
            (Queued, Cancelled),
            (Scheduled, Scheduled),
            (Scheduled, Publishing),
            (Scheduled, Cancelled),
            (Publishing, Published),
            (Publishing, Failed),
            (Publishing, Scheduled),
            (Publishing, Cancelled),
            (Failed, Publishing),
            (Failed, Published),
            (Failed, Cancelled),
        ];
        for from in [Queued, Scheduled, Publishing, Published, Failed, Cancelled] {
            for to in [Queued, Scheduled, Publishing, Published, Failed, Cancelled] {
                let expected = legal.contains(&(from, to));
                assert_eq!(
                    from.can_transition_to(to),
                    expected,
                    "{from} -> {to} should be {}",
                    if expected { "legal" } else { "illegal" }
                );
            }
        }
    }

    #[test]
    fn a_terminal_state_never_leaves_itself() {
        for state in [JobState::Published, JobState::Cancelled] {
            assert!(state.is_terminal());
            for next in [
                JobState::Queued,
                JobState::Scheduled,
                JobState::Publishing,
                JobState::Published,
                JobState::Failed,
                JobState::Cancelled,
            ] {
                assert!(!state.can_transition_to(next), "{state} -> {next}");
            }
        }
    }

    #[test]
    fn a_failed_job_is_retryable_but_a_published_one_is_not() {
        assert!(!JobState::Failed.is_terminal());
        assert!(JobState::Failed.can_transition_to(JobState::Publishing));
        assert!(JobState::Failed.can_transition_to(JobState::Cancelled));
        // A retry that succeeds settles straight to `published`.
        assert!(JobState::Failed.can_transition_to(JobState::Published));
        // The double-post guard: a published job never re-enters publishing.
        assert!(!JobState::Published.can_transition_to(JobState::Publishing));
    }

    #[test]
    fn a_retry_that_succeeds_publishes_the_job() {
        let mut job = job();
        job.transition(JobState::Publishing, 2_000).unwrap();
        job.settle(
            TargetOutcome::failed(PlatformError::new("x", "boom", true), 3_000),
            3_000,
        )
        .unwrap();
        assert_eq!(job.state, JobState::Failed);
        // The retry settles the failed destination without an explicit
        // transition: `failed -> published` is the legal move.
        job.settle(
            TargetOutcome::published(
                PublishEvidence::Published {
                    destination: "x".into(),
                    post_id: "1".into(),
                    url: None,
                },
                4_000,
            ),
            4_000,
        )
        .unwrap();
        assert_eq!(job.state, JobState::Publishing);
        job.settle(
            TargetOutcome::published(
                PublishEvidence::Published {
                    destination: "bluesky".into(),
                    post_id: "2".into(),
                    url: None,
                },
                5_000,
            ),
            5_000,
        )
        .unwrap();
        assert_eq!(job.state, JobState::Published);
    }

    #[test]
    fn an_illegal_transition_is_an_error_and_leaves_the_state_alone() {
        let mut job = job();
        job.transition(JobState::Publishing, 2_000).unwrap();
        job.transition(JobState::Published, 3_000).unwrap();
        let err = job.transition(JobState::Publishing, 4_000).unwrap_err();
        assert_eq!(err.from, JobState::Published);
        assert_eq!(err.to, JobState::Publishing);
        assert_eq!(job.state, JobState::Published);
        assert_eq!(job.updated_ms, 3_000);
    }

    #[test]
    fn a_partial_publish_is_failed_not_published() {
        let mut job = job();
        job.transition(JobState::Publishing, 2_000).unwrap();
        job.settle(
            TargetOutcome::published(
                PublishEvidence::Published {
                    destination: "x".into(),
                    post_id: "1".into(),
                    url: None,
                },
                3_000,
            ),
            3_000,
        )
        .unwrap();
        assert_eq!(job.state, JobState::Publishing);
        job.settle(
            TargetOutcome::failed(PlatformError::new("bluesky", "rate limited", true), 4_000),
            4_000,
        )
        .unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.errors().len(), 1);
        assert_eq!(job.errors()[0].message, "rate limited");
    }

    #[test]
    fn every_target_settled_with_evidence_is_published() {
        let mut job = job();
        job.transition(JobState::Publishing, 2_000).unwrap();
        for destination in ["x", "bluesky"] {
            job.settle(
                TargetOutcome::published(
                    PublishEvidence::Published {
                        destination: destination.into(),
                        post_id: format!("{destination}-1"),
                        url: None,
                    },
                    3_000,
                ),
                3_000,
            )
            .unwrap();
        }
        assert_eq!(job.state, JobState::Published);
        assert!(job.pending_destinations().is_empty());
    }

    #[test]
    fn a_retried_destination_has_one_current_outcome() {
        let mut job = job();
        job.transition(JobState::Publishing, 2_000).unwrap();
        job.settle(
            TargetOutcome::failed(PlatformError::new("x", "boom", true), 3_000),
            3_000,
        )
        .unwrap();
        assert_eq!(job.state, JobState::Failed);
        // A retry re-enters publishing and re-settles the same destination; the
        // failed row is replaced.
        job.transition(JobState::Publishing, 3_500).unwrap();
        job.settle(
            TargetOutcome::published(
                PublishEvidence::Published {
                    destination: "x".into(),
                    post_id: "1".into(),
                    url: None,
                },
                4_000,
            ),
            4_000,
        )
        .unwrap();
        assert_eq!(job.outcomes.len(), 1);
        assert_eq!(job.state, JobState::Publishing);
        assert_eq!(job.pending_destinations(), vec!["bluesky"]);
    }

    #[test]
    fn an_unconfirmed_publish_is_not_a_confirmed_one() {
        let evidence = PublishEvidence::SubmittedUnconfirmed {
            destination: "x".into(),
            detail: "reply lost".into(),
        };
        assert!(!evidence.is_confirmed());
        assert_eq!(evidence.destination(), "x");
    }
}
