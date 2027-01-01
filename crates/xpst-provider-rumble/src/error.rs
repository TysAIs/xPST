//! Refusals, stable codes and the outcome record.
//!
//! Two different things, kept apart on purpose:
//!
//! * a [`Refusal`] is xPST saying no *before* anything was sent, because the
//!   request cannot succeed (no local file, an empty file, a container Rumble
//!   does not take, a URL where a file is required). It names the fix.
//! * a [`PublishOutcome`] is what happened when the attempt was actually made —
//!   including the honest `manual_handoff` outcome, which is **not** a
//!   publication and says so.
//!
//! Collapsing them is how a user ends up reading "publish failed" for a post
//! that was never attempted, or "published" for a rendition that was only
//! copied to a folder.
//!
//! # The stable codes are the Python engine's
//!
//! `RUMBLE_MANUAL_HANDOFF`, `RUMBLE_UPLOAD_ERROR` and `RUMBLE_UPLOAD_UNVERIFIED`
//! are the tokens `src/xpst/platforms/rumble.py` reports, so a surface that
//! already branches on `error.code` keeps working unchanged. The refusal codes
//! (`RUMBLE_MEDIA_*`) are this crate's own: the Python uploader raises
//! `FileNotFoundError`/`ValueError` for those cases instead of returning a
//! coded result, so there is no shipped token to reuse.

use std::fmt;

/// Stable error code for "exported for a human, not uploaded".
///
/// Mirrors `RUMBLE_HANDOFF_CODE` in `src/xpst/platforms/rumble.py`.
pub const RUMBLE_HANDOFF_CODE: &str = "RUMBLE_MANUAL_HANDOFF";
/// Stable error code for "the partner API answered with something unusable".
///
/// Mirrors `RUMBLE_UPLOAD_CODE` in `src/xpst/platforms/rumble.py`.
pub const RUMBLE_UPLOAD_CODE: &str = "RUMBLE_UPLOAD_ERROR";
/// Stable error code for "the partner API answered 2xx without a usable id".
///
/// The Python uploader writes this token inline (`RUMBLE_UPLOAD_UNVERIFIED:
/// response had no video id (…)`); it is a constant here so a caller can branch
/// on it.
pub const RUMBLE_UPLOAD_UNVERIFIED_CODE: &str = "RUMBLE_UPLOAD_UNVERIFIED";

/// The integration status every Rumble result carries.
///
/// Mirrors `manifest.extra["integration"]` and the content contract's
/// `IntegrationStatus.INTEGRATION_UNCERTAIN`.
pub const INTEGRATION_UNCERTAIN: &str = "integration_uncertain";

/// The `mode` value for the partner-API path.
pub const MODE_API: &str = "api";
/// The `mode` value for the manual-handoff path.
pub const MODE_MANUAL_HANDOFF: &str = "manual_handoff";

/// A request xPST refused locally, with a code and a sentence for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Stable machine code (`RUMBLE_MEDIA_NOT_FOUND`, `RUMBLE_MEDIA_EMPTY`).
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

/// What one publish attempt produced — the Python `UploadResult` shape.
///
/// `success` is `true` only for an acknowledged partner-API upload. A handoff
/// is `success = false` with [`RUMBLE_HANDOFF_CODE`] and the exported paths in
/// `metadata["manual_handoff"]` — honest about what happened.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishOutcome {
    pub success: bool,
    pub post_id: Option<String>,
    pub post_url: Option<String>,
    pub error: Option<String>,
    pub retryable: Option<bool>,
    /// The uploader's own machine metadata, in Python's insertion order:
    /// `integration`, `mode`, and `raw` (api) or `manual_handoff` (handoff).
    pub metadata: serde_json::Value,
}

impl PublishOutcome {
    /// The stable code prefix of [`Self::error`], when there is one.
    ///
    /// `RUMBLE_MANUAL_HANDOFF: …` → `Some("RUMBLE_MANUAL_HANDOFF")`.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        self.error
            .as_deref()
            .and_then(|error| error.split_once(':').map(|(code, _)| code))
    }

    /// Whether this outcome is a manual handoff (exported, not uploaded).
    #[must_use]
    pub fn is_handoff(&self) -> bool {
        self.code() == Some(RUMBLE_HANDOFF_CODE)
    }

    /// The handoff record, when this outcome is a handoff.
    #[must_use]
    pub fn handoff(&self) -> Option<&serde_json::Value> {
        self.metadata.get("manual_handoff")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_the_prefix_before_the_first_colon() {
        let outcome = PublishOutcome {
            success: false,
            post_id: None,
            post_url: None,
            error: Some("RUMBLE_UPLOAD_ERROR: 403 partner only".to_string()),
            retryable: Some(true),
            metadata: serde_json::json!({}),
        };
        assert_eq!(outcome.code(), Some("RUMBLE_UPLOAD_ERROR"));
        assert!(!outcome.is_handoff());
    }

    #[test]
    fn a_handoff_outcome_is_recognised_by_its_code() {
        let outcome = PublishOutcome {
            success: false,
            post_id: None,
            post_url: None,
            error: Some("RUMBLE_MANUAL_HANDOFF: nothing was uploaded".to_string()),
            retryable: Some(false),
            metadata: serde_json::json!({"manual_handoff": {"title": "Episode"}}),
        };
        assert!(outcome.is_handoff());
        assert_eq!(
            outcome.handoff().and_then(|record| record.get("title")),
            Some(&serde_json::json!("Episode"))
        );
    }
}
