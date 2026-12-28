//! Refusals and failures.
//!
//! Two different things, kept apart on purpose:
//!
//! * a [`Refusal`] is xPST saying no *before* anything was sent, because the
//!   request cannot succeed (a local video file on a URL-fetch destination, a
//!   501-character text, a 301-second video). It names the fix.
//! * a [`PublishError`] is what happened when a request was actually made.
//!
//! Collapsing them is how a user ends up reading "publish failed" for a post
//! that was never attempted.
//!
//! # Three outcomes, not two
//!
//! "Published" and "failed" do not cover a request that was written and whose
//! answer was lost: Meta may have published the container. That case is
//! [`PublishError::Unconfirmed`], which carries the container id and the
//! read-back that settles it — never a failure message claiming the request
//! could not be sent.
//!
//! The distinction is carried by the *variant*, not by the message, because a
//! caller has to act differently: a `Transport` failure is safe to retry, an
//! `Unconfirmed` one must be reconciled first, and retrying it blind is how a
//! lost answer becomes two posts.
//!
//! # A status-poll timeout is `Unconfirmed` here, not a failure
//!
//! The container exists and Meta may still finish processing it; the publish
//! call has not been made yet. Reporting a failure would invite a retry that
//! creates a *second* container, so the timeout is [`PublishError::Unconfirmed`]
//! carrying the container id — the caller reads the container back and
//! publishes it once it is `FINISHED`, instead of starting over. (The Instagram
//! crate keeps a distinct `StatusPollTimeout` variant for the same fact; the
//! Threads card asks for the shared `Unconfirmed` vocabulary.)

use std::fmt;

use xpst_provider::Unconfirmed;

use crate::classify::ResponseOutcome;

/// A request xPST refused locally, with a code and a sentence for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Stable machine code (`THREADS_NEEDS_URL`, `threads.text.too_long`).
    /// Surfaces key their exit codes and JSON fields off this, never off the
    /// message.
    pub code: &'static str,
    /// What is wrong and what to do about it.
    pub message: String,
}

impl Refusal {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Refusal {}

/// Where in the publish sequence something failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Before any request.
    Preflight,
    /// `POST /<threads-user-id>/threads`.
    CreateContainer,
    /// `GET /<container-id>?fields=status,error_message`.
    PollStatus,
    /// `POST /<threads-user-id>/threads_publish`.
    Publish,
    /// `GET /<media-id>?fields=id,permalink,media_type,text,timestamp`.
    Readback,
    /// `DELETE /<media-id>`.
    Delete,
    /// `GET /<threads-user-id>?fields=id,username`.
    Identity,
}

impl fmt::Display for Stage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Preflight => "preflight",
            Self::CreateContainer => "create container",
            Self::PollStatus => "poll container status",
            Self::Publish => "publish container",
            Self::Readback => "read the post back",
            Self::Delete => "delete the post",
            Self::Identity => "read the account identity",
        };
        formatter.write_str(label)
    }
}

/// A publish attempt that did not produce a published media id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishError {
    /// Refused before any request was made.
    Refused(Refusal),
    /// No answer came back from the transport, at a stage that cannot have
    /// produced a post.
    ///
    /// The wording matters: this variant never claims the request was not
    /// delivered, because the transport cannot know that. Use it only where a
    /// lost request is harmless — creating a container, polling a status,
    /// reading back — or where the transport proved nothing was sent
    /// (`TransportErrorKind::PreSend`). The publish call itself has its own
    /// variant, because losing *that* response may leave a post behind.
    Transport { stage: Stage, detail: String },
    /// The provider answered, and the answer has a meaning (see
    /// [`ResponseOutcome`]).
    Response {
        stage: Stage,
        outcome: ResponseOutcome,
    },
    /// The provider answered successfully but omitted a field this sequence
    /// needs (`id`).
    MissingField {
        stage: Stage,
        field: &'static str,
        body: String,
    },
    /// A 2xx body that is not JSON, at a stage that needs JSON.
    MalformedBody { stage: Stage, detail: String },
    /// The container finished as `ERROR`.
    ContainerFailed { detail: String },
    /// The container expired before it was published (24 hours).
    ContainerExpired { detail: String },
    /// `threads_publish` was sent and no answer came back, so the post may
    /// exist — or the container poll ran out of its budget before the container
    /// was ready, so the container exists and has not been published.
    ///
    /// Resolve it with [`crate::Publisher::resume_publish`], which reads the
    /// container back before doing anything else.
    Unconfirmed(Unconfirmed),
    /// An [`Self::Unconfirmed`] this crate cannot reconcile — it names another
    /// platform, or no container.
    CannotReconcile { detail: String },
}

impl PublishError {
    /// Stable machine code for surfaces that branch on the failure.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Refused(refusal) => refusal.code,
            Self::Transport { .. } => "threads.transport",
            Self::Response { outcome, .. } => outcome.code(),
            Self::MissingField { .. } => "threads.missing_field",
            Self::MalformedBody { .. } => "threads.malformed_body",
            Self::ContainerFailed { .. } => "threads.container_failed",
            Self::ContainerExpired { .. } => "threads.container_expired",
            Self::Unconfirmed(_) => "threads.unconfirmed",
            Self::CannotReconcile { .. } => "threads.cannot_reconcile",
        }
    }

    /// The provider's own words, when the provider had any.
    #[must_use]
    pub fn provider_detail(&self) -> Option<&str> {
        match self {
            Self::Response { outcome, .. } => outcome.detail(),
            Self::MissingField { body, .. } => Some(body),
            Self::MalformedBody { detail, .. } => Some(detail),
            Self::ContainerFailed { detail } | Self::ContainerExpired { detail } => Some(detail),
            Self::Transport { detail, .. } => Some(detail),
            Self::Unconfirmed(unconfirmed) => Some(unconfirmed.detail.as_str()),
            Self::CannotReconcile { detail } => Some(detail),
            Self::Refused(_) => None,
        }
    }

    /// Whether sending the same request again could succeed.
    ///
    /// `Unconfirmed` is deliberately **not** retryable: it may have landed, so a
    /// retry has to be preceded by a read-back. An auth refusal is not retryable
    /// either — retrying reproduces it.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Response { outcome, .. } => outcome.is_transient(),
            Self::Transport { .. } => true,
            Self::Refused(_)
            | Self::MissingField { .. }
            | Self::MalformedBody { .. }
            | Self::ContainerFailed { .. }
            | Self::ContainerExpired { .. }
            | Self::Unconfirmed(_)
            | Self::CannotReconcile { .. } => false,
        }
    }

    /// Whether a human must act before any retry can succeed.
    #[must_use]
    pub fn needs_human(&self) -> bool {
        match self {
            Self::Response { outcome, .. } => outcome.needs_human(),
            Self::Refused(_) => true,
            _ => false,
        }
    }
}

impl fmt::Display for PublishError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusal) => write!(formatter, "{}", refusal.message),
            // Deliberately not "could not be sent": the request may well have
            // arrived. What is known is that no answer came back.
            Self::Transport { stage, detail } => {
                write!(formatter, "Threads gave no answer at {stage}: {detail}")
            }
            Self::Response { stage, outcome } => write!(
                formatter,
                "Threads failed at {stage} ({}): {}",
                outcome.label(),
                outcome.user_message()
            ),
            Self::MissingField { stage, field, .. } => write!(
                formatter,
                "Threads answered at {stage} without the `{field}` field the publish sequence needs."
            ),
            Self::MalformedBody { stage, .. } => write!(
                formatter,
                "Threads answered at {stage} with a body that is not JSON."
            ),
            Self::ContainerFailed { detail } => {
                write!(formatter, "Meta reported that processing failed: {detail}")
            }
            Self::ContainerExpired { detail } => write!(
                formatter,
                "The media container expired before it was published (Meta keeps containers \
                 for 24 hours): {detail}"
            ),
            Self::Unconfirmed(unconfirmed) => formatter.write_str(&unconfirmed.user_message()),
            Self::CannotReconcile { detail } => write!(
                formatter,
                "This unconfirmed outcome cannot be reconciled here: {detail}"
            ),
        }
    }
}

impl std::error::Error for PublishError {}

impl From<Refusal> for PublishError {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(outcome: ResponseOutcome) -> PublishError {
        PublishError::Response {
            stage: Stage::Publish,
            outcome,
        }
    }

    #[test]
    fn an_unconfirmed_outcome_is_never_retryable() {
        let unconfirmed = Unconfirmed::new(
            xpst_provider::Platform::Threads,
            xpst_provider::Operation::PublishContainer,
            vec![xpst_provider::Candidate::container("c1")],
            xpst_provider::Reconciliation::ReadContainerStatus {
                container_id: "c1".to_string(),
                url: "https://graph.threads.net/v1.0/c1?fields=status,error_message".to_string(),
            },
            "the answer was lost",
        );
        let error = PublishError::Unconfirmed(unconfirmed);
        assert!(
            !error.is_retryable(),
            "a lost answer must be reconciled first"
        );
        assert_eq!(error.code(), "threads.unconfirmed");
    }

    #[test]
    fn a_transient_response_is_retryable_and_an_auth_refusal_is_not() {
        assert!(response(ResponseOutcome::ServerError {
            status: 503,
            detail: String::new()
        })
        .is_retryable());
        assert!(response(ResponseOutcome::RateLimited {
            retry_after_seconds: Some(60),
            detail: String::new()
        })
        .is_retryable());
        let auth = response(ResponseOutcome::AuthRejected {
            detail: String::new(),
            subcode: None,
            missing_permission: None,
        });
        assert!(!auth.is_retryable());
        assert!(auth.needs_human());
    }

    #[test]
    fn a_container_failure_is_terminal_and_carries_metas_words() {
        let error = PublishError::ContainerFailed {
            detail: "FAILED_DOWNLOADING_VIDEO".to_string(),
        };
        assert_eq!(error.code(), "threads.container_failed");
        assert!(!error.is_retryable());
        assert_eq!(error.provider_detail(), Some("FAILED_DOWNLOADING_VIDEO"));
        assert!(error.to_string().contains("FAILED_DOWNLOADING_VIDEO"));
    }

    #[test]
    fn a_refusal_keeps_its_own_code() {
        let error = PublishError::Refused(Refusal::new("THREADS_NEEDS_URL", "host it"));
        assert_eq!(error.code(), "THREADS_NEEDS_URL");
        assert!(error.needs_human());
        assert!(!error.is_retryable());
    }
}
