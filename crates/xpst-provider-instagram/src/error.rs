//! Refusals and failures.
//!
//! Two different things, kept apart on purpose:
//!
//! * a [`Refusal`] is xPST saying no *before* anything was sent, because the
//!   request cannot succeed (a local image on a URL-only path, an eleventh
//!   carousel item, a 2,201-character caption). It names the fix.
//! * a [`PublishError`] is what happened when a request was actually made.
//!
//! Collapsing them is how a user ends up reading "publish failed" for a carousel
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

use std::fmt;

use xpst_provider::Unconfirmed;

use crate::classify::ResponseOutcome;

/// A request xPST refused locally, with a code and a sentence for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Stable machine code (`instagram.image.needs_public_url`). Surfaces key
    /// their exit codes and JSON fields off this, never off the message.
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
    /// `GET /<IG_ID>/content_publishing_limit`.
    ReadQuota,
    /// `POST /<IG_ID>/media`.
    CreateContainer,
    /// `POST https://rupload.facebook.com/ig-api-upload/…`.
    UploadMedia,
    /// `GET /<container-id>?fields=status_code,status`.
    PollStatus,
    /// `POST /<IG_ID>/media_publish`.
    Publish,
}

impl fmt::Display for Stage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Preflight => "preflight",
            Self::ReadQuota => "read publishing quota",
            Self::CreateContainer => "create container",
            Self::UploadMedia => "upload media",
            Self::PollStatus => "poll container status",
            Self::Publish => "publish container",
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
    /// uploading bytes — or where the transport proved nothing was sent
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
    /// The resumable upload endpoint refused the bytes.
    UploadRejected { detail: String, retriable: bool },
    /// A local file could not be read, sized or streamed.
    ///
    /// Its own variant because it is the one failure that is entirely local: the
    /// file was truncated, replaced or unreadable mid-upload, and nothing the
    /// platform did caused it.
    MediaIo { detail: String },
    /// Status polling hit its attempt or time bound.
    ///
    /// Carries the container id (`C-12`) so a caller can resume a slow
    /// transcode instead of re-uploading the video: the container is still
    /// valid for 24 hours.
    StatusPollTimeout {
        attempts: u32,
        elapsed_ms: u64,
        container_id: String,
    },
    /// The container finished as `ERROR`.
    ContainerFailed { detail: String },
    /// The container expired before it was published (24 hours).
    ContainerExpired { detail: String },
    /// The container reports `PUBLISHED`: publishing it again would fail.
    AlreadyPublished { container_id: String },
    /// `media_publish` was sent and no answer came back, so the post may exist.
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
            Self::Transport { .. } => "instagram.transport",
            Self::Response { outcome, .. } => outcome.label(),
            Self::MissingField { .. } => "instagram.missing_field",
            Self::MalformedBody { .. } => "instagram.malformed_body",
            Self::UploadRejected { .. } => "instagram.upload_rejected",
            Self::MediaIo { .. } => "instagram.media_io",
            Self::StatusPollTimeout { .. } => "instagram.status_timeout",
            Self::ContainerFailed { .. } => "instagram.container_failed",
            Self::ContainerExpired { .. } => "instagram.container_expired",
            Self::AlreadyPublished { .. } => "instagram.already_published",
            Self::Unconfirmed(_) => "instagram.unconfirmed",
            Self::CannotReconcile { .. } => "instagram.cannot_reconcile",
        }
    }

    /// The provider's own words, when the provider had any.
    #[must_use]
    pub fn provider_detail(&self) -> Option<&str> {
        match self {
            Self::Response { outcome, .. } => outcome.detail(),
            Self::MissingField { body, .. } => Some(body),
            Self::MalformedBody { detail, .. } => Some(detail),
            Self::UploadRejected { detail, .. } => Some(detail),
            Self::MediaIo { detail } => Some(detail),
            Self::ContainerFailed { detail } | Self::ContainerExpired { detail } => Some(detail),
            Self::Transport { detail, .. } => Some(detail),
            Self::Unconfirmed(unconfirmed) => Some(unconfirmed.detail.as_str()),
            Self::CannotReconcile { detail } => Some(detail),
            Self::Refused(_) | Self::StatusPollTimeout { .. } | Self::AlreadyPublished { .. } => {
                None
            }
        }
    }

    /// Whether sending the same request again could succeed.
    ///
    /// `Unconfirmed` is deliberately **not** retryable: it may have landed, so a
    /// retry has to be preceded by a read-back. A challenge, a policy block and
    /// an auth refusal are not retryable either — retrying reproduces them.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Response { outcome, .. } => outcome.is_transient(),
            Self::Transport { .. } | Self::MediaIo { .. } | Self::StatusPollTimeout { .. } => true,
            Self::UploadRejected { retriable, .. } => *retriable,
            Self::Refused(_)
            | Self::MissingField { .. }
            | Self::MalformedBody { .. }
            | Self::ContainerFailed { .. }
            | Self::ContainerExpired { .. }
            | Self::AlreadyPublished { .. }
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
                write!(formatter, "Instagram gave no answer at {stage}: {detail}")
            }
            Self::Response { stage, outcome } => write!(
                formatter,
                "Instagram failed at {stage} ({}): {}",
                outcome.label(),
                outcome.user_message()
            ),
            Self::MissingField { stage, field, .. } => write!(
                formatter,
                "Instagram answered at {stage} without the `{field}` field the publish sequence needs."
            ),
            Self::MalformedBody { stage, .. } => write!(
                formatter,
                "Instagram answered at {stage} with a body that is not JSON."
            ),
            Self::UploadRejected { detail, .. } => {
                write!(formatter, "Meta's upload endpoint refused the media: {detail}")
            }
            Self::MediaIo { detail } => {
                write!(formatter, "The local media file could not be streamed: {detail}")
            }
            Self::StatusPollTimeout {
                attempts,
                elapsed_ms,
                container_id,
            } => write!(
                formatter,
                "Instagram did not finish processing container {container_id} within the polling \
                 budget ({attempts} checks, {elapsed_ms} ms). The container is still valid for 24 \
                 hours, so it can be resumed — publishing it again creates a second post."
            ),
            Self::ContainerFailed { detail } => {
                write!(formatter, "Meta reported that processing failed: {detail}")
            }
            Self::ContainerExpired { detail } => write!(
                formatter,
                "The media container expired before it was published (Meta keeps containers \
                 for 24 hours): {detail}"
            ),
            Self::AlreadyPublished { container_id } => write!(
                formatter,
                "Container {container_id} is already published; publishing it again would duplicate the post."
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
            xpst_provider::Platform::Instagram,
            xpst_provider::Operation::PublishContainer,
            vec![xpst_provider::Candidate::container("c1")],
            xpst_provider::Reconciliation::ReadContainerStatus {
                container_id: "c1".to_string(),
                url: "https://graph.facebook.com/v26.0/c1?fields=status_code,status".to_string(),
            },
            "the answer was lost",
        );
        let error = PublishError::Unconfirmed(unconfirmed);
        assert!(
            !error.is_retryable(),
            "a lost answer must be reconciled first"
        );
        assert_eq!(error.code(), "instagram.unconfirmed");
    }

    #[test]
    fn a_transient_response_is_retryable_and_a_challenge_is_not() {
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
        let challenge = response(ResponseOutcome::ChallengeRequired {
            detail: String::new(),
        });
        assert!(!challenge.is_retryable());
        assert!(challenge.needs_human());
    }

    #[test]
    fn a_status_timeout_names_the_container_so_it_can_be_resumed() {
        let error = PublishError::StatusPollTimeout {
            attempts: 5,
            elapsed_ms: 240_000,
            container_id: "container-7".to_string(),
        };
        let rendered = error.to_string();
        assert!(rendered.contains("container-7"), "{rendered}");
        assert!(rendered.contains("resumed"), "{rendered}");
        assert!(error.is_retryable());
    }

    #[test]
    fn a_media_io_failure_is_its_own_code() {
        let error = PublishError::MediaIo {
            detail: "the file ended early".to_string(),
        };
        assert_eq!(error.code(), "instagram.media_io");
        assert!(error.is_retryable());
        assert!(error.to_string().contains("local media file"));
    }
}
