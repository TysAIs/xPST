//! Refusals and failures.
//!
//! Two different things, kept apart on purpose:
//!
//! * a [`Refusal`] is xPST saying no *before* anything was sent, because the
//!   request cannot succeed (no access token, a caption past 2,200 characters,
//!   a requested visibility the route cannot honour, a video outside TikTok's
//!   envelope, a delete the API does not offer). It names the fix.
//! * a [`PublishError`] is what happened when a request was actually made.
//!
//! Collapsing them is how a user ends up reading "publish failed" for a post
//! that was never attempted.
//!
//! # Three outcomes, not two
//!
//! "Published" and "failed" do not cover a request that was written and whose
//! answer was lost: TikTok may have received the bytes and may publish the
//! video. That case is [`PublishError::Unconfirmed`], which carries the
//! `publish_id` and the read-back that settles it (`status/fetch`) — never a
//! failure message claiming the request could not be sent.
//!
//! The distinction is carried by the *variant*, not by the message, because a
//! caller has to act differently: a `Transport` failure is safe to retry, an
//! `Unconfirmed` one must be reconciled first, and retrying it blind is how a
//! lost answer becomes two posts.
//!
//! # The stable codes are the Python engine's where one exists
//!
//! `TIKTOK_NOT_CONFIGURED`, `TIKTOK_VISIBILITY_REFUSED`, `TIKTOK_CAPTION_TOO_LONG`,
//! `TIKTOK_AUTH_EXPIRED`, `TIKTOK_RATE_LIMITED`, `TIKTOK_PUBLISH_FAILED`,
//! `TIKTOK_PUBLISH_UNVERIFIED`, `TIKTOK_NETWORK_ERROR` and the `TIKTOK_*_ERROR`
//! family are the tokens `src/xpst/platforms/tiktok.py` reports, so a surface
//! that already branches on `error.code` keeps working. Where the Python
//! connector collapses every non-401/429 HTTP failure into `TIKTOK_HTTP_ERROR`,
//! this crate names the class (`TIKTOK_PERMISSION_DENIED`,
//! `TIKTOK_UNAUDITED_CLIENT`, `TIKTOK_POLICY_BLOCKED`, `TIKTOK_API_ERROR`,
//! `TIKTOK_SERVER_ERROR`) — a recorded divergence, asserted in the parity test.

use std::fmt;

use xpst_provider::Unconfirmed;

use crate::classify::ResponseOutcome;

/// A request xPST refused locally, with a code and a sentence for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Stable machine code (`TIKTOK_NOT_CONFIGURED`, `TIKTOK_VISIBILITY_REFUSED`).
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
    /// `POST /v2/post/publish/creator_info/query/`.
    CreatorInfo,
    /// `POST /v2/post/publish/video/init/`.
    Init,
    /// `PUT <upload_url>`.
    Upload,
    /// `POST /v2/post/publish/status/fetch/`.
    PollStatus,
    /// `POST /v2/post/publish/video/upload/` — the inbox-draft init.
    DraftInit,
    /// `PUT <upload_url>` for an inbox draft.
    DraftUpload,
    /// `GET /v2/user/info/`.
    Identity,
    /// `delete` — refused locally, because the API has no delete endpoint.
    Delete,
}

impl fmt::Display for Stage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Preflight => "preflight",
            Self::CreatorInfo => "query creator info",
            Self::Init => "initialise the upload",
            Self::Upload => "upload the video",
            Self::PollStatus => "poll the publish status",
            Self::DraftInit => "initialise the inbox draft",
            Self::DraftUpload => "upload the inbox draft",
            Self::Identity => "read the account identity",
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
    /// lost request is harmless — querying creator info, initialising a
    /// container (which cannot publish without the bytes), reading the identity
    /// — or where the transport proved nothing was sent
    /// (`TransportErrorKind::PreSend`). The upload and the status poll have
    /// their own `Unconfirmed` outcome, because losing *those* answers may
    /// leave a post behind.
    Transport { stage: Stage, detail: String },
    /// The provider answered, and the answer has a meaning (see
    /// [`ResponseOutcome`]).
    Response {
        stage: Stage,
        outcome: ResponseOutcome,
    },
    /// The provider answered successfully but omitted a field this sequence
    /// needs (`publish_id`, `upload_url`, `status`).
    MissingField {
        stage: Stage,
        field: &'static str,
        body: String,
    },
    /// A 2xx body that is not JSON, at a stage that needs JSON.
    MalformedBody { stage: Stage, detail: String },
    /// The upload endpoint refused the bytes (a non-2xx `PUT` answer that is
    /// not an auth or throttle refusal).
    ///
    /// `stage` is [`Stage::Upload`] for a Direct Post and [`Stage::DraftUpload`]
    /// for an inbox draft, so the code names the route that failed
    /// (`TIKTOK_UPLOAD_ERROR` vs `TIKTOK_DRAFT_UPLOAD_ERROR` — the Python
    /// reference's own two tokens).
    UploadRejected {
        stage: Stage,
        detail: String,
        retriable: bool,
    },
    /// A local file could not be read, sized or streamed.
    ///
    /// Its own variant because it is the one failure that is entirely local: the
    /// file was truncated, replaced or unreadable mid-upload, and nothing the
    /// platform did caused it.
    MediaIo { detail: String },
    /// The publish finished as `FAIL` / `FAILED` / `ERROR`.
    ///
    /// Terminal: TikTok reported the platform's own `fail_reason`, and the
    /// publish will not complete on its own.
    PublishFailed { publish_id: String, detail: String },
    /// The status reported a published state (`SUCCESS`, `PUBLISH_COMPLETE`, …)
    /// but carried neither a post id nor a public URL.
    ///
    /// The post exists — TikTok said so — but nothing here can name it, so it
    /// is reported as unverified rather than as a failure that invites a
    /// second upload.
    PublishUnverified { publish_id: String, detail: String },
    /// The upload or the status poll was written and no answer came back, or
    /// the poll ran out of its budget while TikTok was still processing: the
    /// publish may have landed.
    ///
    /// Resolve it with [`crate::Publisher::reconcile`], which reads the publish
    /// status back before anything is retried.
    Unconfirmed(Unconfirmed),
    /// An [`Self::Unconfirmed`] this crate cannot reconcile — it names another
    /// platform, or no `publish_id`.
    CannotReconcile { detail: String },
}

impl PublishError {
    /// Stable machine code for surfaces that branch on the failure.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Refused(refusal) => refusal.code,
            Self::Transport { .. } => "TIKTOK_NETWORK_ERROR",
            Self::Response { outcome, .. } => outcome.code(),
            Self::MissingField { stage, .. } => match stage {
                Stage::Init => "TIKTOK_INIT_ERROR",
                Stage::DraftInit => "TIKTOK_DRAFT_INIT_ERROR",
                Stage::PollStatus => "TIKTOK_PUBLISH_ERROR",
                _ => "TIKTOK_MISSING_FIELD",
            },
            Self::MalformedBody { .. } => "TIKTOK_MALFORMED_BODY",
            Self::UploadRejected { stage, .. } => match stage {
                Stage::DraftUpload => "TIKTOK_DRAFT_UPLOAD_ERROR",
                _ => "TIKTOK_UPLOAD_ERROR",
            },
            Self::MediaIo { .. } => "TIKTOK_MEDIA_IO",
            Self::PublishFailed { .. } => "TIKTOK_PUBLISH_FAILED",
            Self::PublishUnverified { .. } => "TIKTOK_PUBLISH_UNVERIFIED",
            Self::Unconfirmed(_) => "TIKTOK_PUBLISH_UNCONFIRMED",
            Self::CannotReconcile { .. } => "tiktok.cannot_reconcile",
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
            Self::PublishFailed { detail, .. } | Self::PublishUnverified { detail, .. } => {
                Some(detail)
            }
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
            Self::Transport { .. } | Self::MediaIo { .. } => true,
            Self::UploadRejected { retriable, .. } => *retriable,
            Self::Refused(_)
            | Self::MissingField { .. }
            | Self::MalformedBody { .. }
            | Self::PublishFailed { .. }
            | Self::PublishUnverified { .. }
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
                write!(formatter, "TikTok gave no answer at {stage}: {detail}")
            }
            Self::Response { stage, outcome } => write!(
                formatter,
                "TikTok failed at {stage} ({}): {}",
                outcome.label(),
                outcome.user_message()
            ),
            Self::MissingField { stage, field, .. } => write!(
                formatter,
                "TikTok answered at {stage} without the `{field}` field the publish sequence needs."
            ),
            Self::MalformedBody { stage, .. } => write!(
                formatter,
                "TikTok answered at {stage} with a body that is not JSON."
            ),
            Self::UploadRejected { stage, detail, .. } => match stage {
                Stage::DraftUpload => write!(
                    formatter,
                    "TikTok's draft upload endpoint refused the video: {detail}"
                ),
                _ => write!(
                    formatter,
                    "TikTok's upload endpoint refused the video: {detail}"
                ),
            },
            Self::MediaIo { detail } => {
                write!(
                    formatter,
                    "The local video file could not be streamed: {detail}"
                )
            }
            Self::PublishFailed { publish_id, detail } => write!(
                formatter,
                "TikTok reported that publish {publish_id} failed: {detail}"
            ),
            Self::PublishUnverified { publish_id, detail } => write!(
                formatter,
                "TikTok reported publish {publish_id} as published but returned no post id or \
                 public URL ({detail}); the post exists but cannot be named from this answer."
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
            stage: Stage::Init,
            outcome,
        }
    }

    #[test]
    fn an_unconfirmed_outcome_is_never_retryable() {
        let unconfirmed = Unconfirmed::new(
            xpst_provider::Platform::TikTok,
            xpst_provider::Operation::PublishVideo,
            vec![xpst_provider::Candidate::publish_id("v_pub_file_1")],
            xpst_provider::Reconciliation::ReadPublishStatus {
                publish_id: "v_pub_file_1".to_string(),
                url: "https://open.tiktokapis.com/v2/post/publish/status/fetch/".to_string(),
            },
            "the answer was lost",
        );
        let error = PublishError::Unconfirmed(unconfirmed);
        assert!(
            !error.is_retryable(),
            "a lost answer must be reconciled first"
        );
        assert_eq!(error.code(), "TIKTOK_PUBLISH_UNCONFIRMED");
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
        let auth = response(ResponseOutcome::AuthExpired {
            detail: String::new(),
        });
        assert!(!auth.is_retryable());
        assert!(auth.needs_human());
        assert_eq!(auth.code(), "TIKTOK_AUTH_EXPIRED");
    }

    #[test]
    fn a_publish_failure_names_the_publish_id_and_the_platform_reason() {
        let error = PublishError::PublishFailed {
            publish_id: "v_pub_file_1".to_string(),
            detail: "video_pull_failed".to_string(),
        };
        let rendered = error.to_string();
        assert!(rendered.contains("v_pub_file_1"), "{rendered}");
        assert!(rendered.contains("video_pull_failed"), "{rendered}");
        assert_eq!(error.code(), "TIKTOK_PUBLISH_FAILED");
        assert!(!error.is_retryable());
    }

    #[test]
    fn a_media_io_failure_is_its_own_code() {
        let error = PublishError::MediaIo {
            detail: "the file ended early".to_string(),
        };
        assert_eq!(error.code(), "TIKTOK_MEDIA_IO");
        assert!(error.is_retryable());
        assert!(error.to_string().contains("local video file"));
    }
}
