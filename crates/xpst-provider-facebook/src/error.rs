//! Refusals and failures.
//!
//! Two different things, kept apart on purpose:
//!
//! * a [`Refusal`] is xPST saying no *before* anything was sent, because the
//!   request cannot succeed (no Page id or Page token, a Page id that is not
//!   among the administered Pages, a local file that does not exist). It names
//!   the fix.
//! * a [`PublishError`] is what happened when a request was actually made.
//!
//! Collapsing them is how a user ends up reading "publish failed" for a post
//! that was never attempted.
//!
//! # Three outcomes, not two
//!
//! "Published" and "failed" do not cover a request that was written and whose
//! answer was lost: the Graph API has no idempotency key, so Meta may have
//! created the post. That case is [`PublishError::Unconfirmed`], which names the
//! Page whose feed settles it — never a failure message claiming the request
//! could not be sent.
//!
//! The distinction is carried by the *variant*, not by the message, because a
//! caller has to act differently: a `Transport` failure is safe to retry, an
//! `Unconfirmed` one must be reconciled first, and retrying it blind is how a
//! lost answer becomes two posts.
//!
//! # The stable codes are the Python engine's
//!
//! Every refusal and failure carries the same machine token the shipped Python
//! connector reports (`FACEBOOK_NOT_CONFIGURED`, `FACEBOOK_PAGE_REQUIRED`,
//! `FACEBOOK_PAGE_NOT_FOUND`, `FACEBOOK_PAGE_MISMATCH`, `FACEBOOK_MEDIA_NOT_FOUND`,
//! `FACEBOOK_PUBLISH_ERROR`, and the `_ERROR_CODE_MAP` family), so a surface
//! that already branches on `error.code` keeps working unchanged.

use std::fmt;

use xpst_provider::Unconfirmed;

use crate::classify::ResponseOutcome;

/// A request xPST refused locally, with a code and a sentence for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Stable machine code (`FACEBOOK_NOT_CONFIGURED`, `FACEBOOK_PAGE_REQUIRED`).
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

/// Where in the Page sequence something failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Before any request.
    Preflight,
    /// `GET /me/accounts` — Page discovery.
    ListPages,
    /// `GET /<page-id>?fields=…` — identity/health.
    ReadPage,
    /// `GET /<page-id>/feed` — the read-back that settles a lost publish.
    ReadFeed,
    /// `POST /<page-id>/videos` (video host).
    PublishVideo,
    /// `POST /<page-id>/photos`.
    PublishPhoto,
    /// `POST /<page-id>/feed`.
    PublishText,
    /// `DELETE /<post-id>`.
    Delete,
}

impl fmt::Display for Stage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Preflight => "preflight",
            Self::ListPages => "list Pages",
            Self::ReadPage => "read the Page identity",
            Self::ReadFeed => "read the Page feed",
            Self::PublishVideo => "publish the video",
            Self::PublishPhoto => "publish the photo",
            Self::PublishText => "publish the text post",
            Self::Delete => "delete the post",
        };
        formatter.write_str(label)
    }
}

/// A publish attempt that did not produce a published post id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishError {
    /// Refused before any request was made.
    Refused(Refusal),
    /// No answer came back from the transport, at a stage that cannot have
    /// produced a post.
    ///
    /// The wording matters: this variant never claims the request was not
    /// delivered, because the transport cannot know that. Use it only where a
    /// lost request is harmless — listing Pages, reading the Page identity,
    /// deleting — or where the transport proved nothing was sent
    /// (`TransportErrorKind::PreSend`). The publish calls themselves have their
    /// own variant, because losing *that* response may leave a post behind.
    Transport { stage: Stage, detail: String },
    /// The provider answered, and the answer has a meaning (see
    /// [`ResponseOutcome`]).
    Response {
        stage: Stage,
        outcome: ResponseOutcome,
    },
    /// The provider answered successfully but omitted a field this sequence
    /// needs (`id` / `post_id`).
    MissingField {
        stage: Stage,
        field: &'static str,
        body: String,
    },
    /// A 2xx body that is not JSON, at a stage that needs JSON.
    MalformedBody { stage: Stage, detail: String },
    /// The stored Page token belongs to a different Page than the configured
    /// one (`FACEBOOK_PAGE_MISMATCH`).
    ///
    /// The Python `check_health` reports this as a health failure rather than a
    /// publish error; carrying it as its own variant keeps the sentence and the
    /// code in one place.
    PageMismatch { expected: String, actual: String },
    /// A publish POST was sent and no answer came back, so the post may exist.
    ///
    /// Resolve it with [`crate::Publisher::reconcile`], which reads the Page's
    /// feed back before anything is retried.
    Unconfirmed(Unconfirmed),
    /// An [`Self::Unconfirmed`] this crate cannot reconcile — it names another
    /// platform, or no Page.
    CannotReconcile { detail: String },
}

impl PublishError {
    /// Stable machine code for surfaces that branch on the failure.
    ///
    /// The refusal and response codes are the Python connector's own tokens;
    /// the crate-internal failures use the `facebook.*` family.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Refused(refusal) => refusal.code,
            Self::Transport { .. } => "FACEBOOK_NETWORK_ERROR",
            Self::Response { outcome, .. } => outcome.code(),
            Self::MissingField { .. } => "FACEBOOK_PUBLISH_ERROR",
            Self::MalformedBody { .. } => "FACEBOOK_ERROR",
            Self::PageMismatch { .. } => "FACEBOOK_PAGE_MISMATCH",
            Self::Unconfirmed(_) => "FACEBOOK_PUBLISH_UNCONFIRMED",
            Self::CannotReconcile { .. } => "facebook.cannot_reconcile",
        }
    }

    /// The provider's own words, when the provider had any.
    #[must_use]
    pub fn provider_detail(&self) -> Option<&str> {
        match self {
            Self::Response { outcome, .. } => outcome.detail(),
            Self::MissingField { body, .. } => Some(body),
            Self::MalformedBody { detail, .. } => Some(detail),
            Self::PageMismatch { .. } => None,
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
            | Self::PageMismatch { .. }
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
                write!(formatter, "Facebook gave no answer at {stage}: {detail}")
            }
            Self::Response { stage, outcome } => {
                // The provider's own words are part of the error text: the
                // Python connector's message carries Facebook's sentence and
                // code (`Invalid OAuth access token. (code 190)`), and a user
                // debugging a refusal needs them.
                match outcome.detail().filter(|detail| !detail.is_empty()) {
                    Some(detail) => write!(
                        formatter,
                        "Facebook failed at {stage} ({}): {} — {detail}",
                        outcome.label(),
                        outcome.user_message()
                    ),
                    None => write!(
                        formatter,
                        "Facebook failed at {stage} ({}): {}",
                        outcome.label(),
                        outcome.user_message()
                    ),
                }
            }
            Self::MissingField { stage, field, .. } => write!(
                formatter,
                "FACEBOOK_PUBLISH_ERROR: Facebook answered at {stage} without the `{field}` field \
                 the publish sequence needs."
            ),
            Self::MalformedBody { stage, .. } => write!(
                formatter,
                "Facebook answered at {stage} with a body that is not JSON."
            ),
            Self::PageMismatch { expected, actual } => write!(
                formatter,
                "FACEBOOK_PAGE_MISMATCH: the stored Page token belongs to Page {actual}, not \
                 {expected}. Run `xpst auth facebook` again."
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
            stage: Stage::PublishText,
            outcome,
        }
    }

    #[test]
    fn an_unconfirmed_outcome_is_never_retryable() {
        let unconfirmed = Unconfirmed::new(
            xpst_provider::Platform::Meta,
            xpst_provider::Operation::CreatePagePost,
            vec![xpst_provider::Candidate::page("111111111111111")],
            xpst_provider::Reconciliation::ReadPageFeed {
                page_id: "111111111111111".to_string(),
                url: "https://graph.facebook.com/v26.0/111111111111111/feed?fields=id,message,created_time&limit=25".to_string(),
            },
            "the answer was lost",
        );
        let error = PublishError::Unconfirmed(unconfirmed);
        assert!(
            !error.is_retryable(),
            "a lost answer must be reconciled first"
        );
        assert_eq!(error.code(), "FACEBOOK_PUBLISH_UNCONFIRMED");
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
            retry_after_hint: Some("60".to_string()),
            detail: String::new()
        })
        .is_retryable());
        let auth = response(ResponseOutcome::InvalidToken {
            detail: String::new(),
            subcode: None,
        });
        assert!(!auth.is_retryable());
        assert!(auth.needs_human());
    }

    #[test]
    fn a_missing_id_is_the_python_publish_error_code() {
        let error = PublishError::MissingField {
            stage: Stage::PublishVideo,
            field: "id",
            body: "{}".to_string(),
        };
        assert_eq!(error.code(), "FACEBOOK_PUBLISH_ERROR");
        assert!(!error.is_retryable());
        assert!(error.to_string().contains("FACEBOOK_PUBLISH_ERROR"));
    }

    #[test]
    fn a_refusal_keeps_its_own_code() {
        let error = PublishError::Refused(Refusal::new(
            "FACEBOOK_NOT_CONFIGURED",
            "a Page id and token are required",
        ));
        assert_eq!(error.code(), "FACEBOOK_NOT_CONFIGURED");
        assert!(error.needs_human());
        assert!(!error.is_retryable());
    }
}
