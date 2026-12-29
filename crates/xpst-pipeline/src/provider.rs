//! The provider boundary: what a destination reports, and what the pipeline
//! will accept as an answer.
//!
//! A provider is a platform adapter. It knows how to put one intent on one
//! platform and it knows nothing about pacing — the pipeline has already made
//! the limits decision before the call, and this trait has no way to check a
//! limit again. That asymmetry is deliberate: pacing lives in exactly one place.
//!
//! Two kinds of answer matter more than the rest:
//!
//! * [`ProviderOutcome::Duplicate`] — the platform already has this content.
//!   Reporting it as `Published` would be a lie that inflates the post count and
//!   hides a dedupe no-op, so it is its own variant.
//! * [`ProviderOutcome::Unknown`] — the call may have landed. The pipeline marks
//!   the destination `Unconfirmed` and keeps the attempt lease; the next run
//!   reconciles before it retries. Retrying this blind is how a retry
//!   double-posts.
//!
//! [`DestinationPublisher::reconcile`] is the read-back half. Its default is
//! `Unknown`, which is the honest answer for an adapter with no read-only lookup
//! and the safe one: an outcome nobody can verify stays blocked rather than
//! being retried.

use std::collections::BTreeMap;

use async_trait::async_trait;

use crate::intent::{normalize_platform, DeliveryKey, DestinationIntent};
use crate::outcome::FailureClass;

/// What a provider reports about one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderOutcome {
    /// The platform acknowledged a new post.
    Published {
        post_id: String,
        url: Option<String>,
        /// The platform's own content identifier, when it returned one.
        cid: Option<String>,
        /// The account handle the post was published as, when the platform
        /// reported one.
        handle: Option<String>,
        /// The uploader's own machine metadata, which the MCP document serves
        /// verbatim under `results.<p>.metadata`. Empty when it reported none.
        metadata: serde_json::Map<String, serde_json::Value>,
    },
    /// The platform already holds this content; nothing was posted.
    ///
    /// `detail` is the uploader's own sentence for the duplicate, when it has
    /// one: the shipped document reports it as the row's `error`, so a surface
    /// that dropped it would serve a different document for the same fact.
    Duplicate {
        existing_post_id: Option<String>,
        detail: Option<String>,
    },
    /// The platform said "not now" (a window, a maintenance pause).
    Deferred {
        resume_after_ms: i64,
        detail: String,
    },
    /// The provider refused the request locally, without publishing anything.
    Refused { code: String, detail: String },
    /// The attempt failed.
    Failed {
        class: FailureClass,
        code: String,
        detail: String,
        /// The uploader's own machine-readable metadata, when it reported any.
        metadata: serde_json::Value,
        /// Whether the uploader DECLARED a retryability class.
        ///
        /// The shipped `UploadResult.retryable` is `None` for most failures, and
        /// `_result_to_dict` emits `retryable`/`terminal` only when it is not.
        /// The pipeline always knows a [`FailureClass`], so the adapter records
        /// whether the uploader said so; a surface serves the keys only then.
        declared_retryable: bool,
    },
    /// The platform answered with a rate limit. Not a failure; the account has
    /// to wait, and the gate is told.
    RateLimited {
        retry_after_ms: Option<i64>,
        detail: String,
        /// The uploader's own machine metadata for the answer
        /// (`{code: rate_limited, retry_after_s, status: 429}`), which the MCP
        /// document serves verbatim. Empty when the adapter reported none.
        metadata: serde_json::Map<String, serde_json::Value>,
    },
    /// The call's result cannot be determined locally.
    ///
    /// `code` is the adapter's own stable code when it has one
    /// (`YOUTUBE_UPLOAD_UNCONFIRMED`), because the shipped document reports the
    /// uploader's code and a caller branches on it. `None` is the generic
    /// `PROVIDER_OUTCOME_UNKNOWN`.
    Unknown {
        detail: String,
        code: Option<String>,
        /// The uploader's own machine metadata for the attempt, when it
        /// reported any. An unconfirmed attempt is still an `UploadResult` the
        /// shipped engine built, and the MCP document serves its metadata.
        metadata: serde_json::Map<String, serde_json::Value>,
    },
}

impl ProviderOutcome {
    /// An unconfirmed attempt with no adapter-specific code.
    #[must_use]
    pub fn unknown(detail: impl Into<String>) -> Self {
        Self::Unknown {
            detail: detail.into(),
            code: None,
            metadata: serde_json::Map::new(),
        }
    }

    /// A retryable failure.
    #[must_use]
    pub fn retryable(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Failed {
            class: FailureClass::Retryable,
            code: code.into(),
            detail: detail.into(),
            metadata: serde_json::Value::Null,
            declared_retryable: true,
        }
    }

    /// A failure retrying cannot fix.
    #[must_use]
    pub fn permanent(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Failed {
            class: FailureClass::Permanent,
            code: code.into(),
            detail: detail.into(),
            metadata: serde_json::Value::Null,
            declared_retryable: true,
        }
    }
}

/// What a read-back found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// The post is there: the ambiguous attempt did land.
    Found {
        post_id: String,
        url: Option<String>,
    },
    /// Nothing is there: the ambiguous attempt did not land, so a retry is safe.
    Absent,
    /// The read-back could not answer. The destination stays unconfirmed and is
    /// not retried.
    Unknown {
        detail: String,
        /// The rate-limit window the provider declared on the response that
        /// produced this `Unknown`, in milliseconds, when one was carried
        /// (C-09 readback windows surface here instead of being dropped at
        /// the adapter translation).
        retry_after_ms: Option<i64>,
    },
}

impl ReconcileOutcome {
    /// A read-back that cannot answer.
    #[must_use]
    pub fn unknown(detail: impl Into<String>) -> Self {
        Self::Unknown {
            detail: detail.into(),
            retry_after_ms: None,
        }
    }

    /// A read-back that cannot answer, carrying the provider's rate-limit
    /// window when it declared one.
    #[must_use]
    pub fn unknown_with_retry_after(
        detail: impl Into<String>,
        retry_after_ms: Option<i64>,
    ) -> Self {
        Self::Unknown {
            detail: detail.into(),
            retry_after_ms,
        }
    }
}

/// One publishing destination.
#[async_trait]
pub trait DestinationPublisher: Send + Sync {
    /// The platform id this adapter publishes to (`"x"`, `"bluesky"`, …).
    fn platform(&self) -> &str;

    /// Publish one intent.
    ///
    /// Called only after the limits gate said ALLOW.
    async fn publish(&self, intent: &DestinationIntent) -> ProviderOutcome;

    /// Read back whether the attempt for `key` landed.
    async fn reconcile(&self, key: &DeliveryKey) -> ReconcileOutcome {
        let _ = key;
        ReconcileOutcome::unknown(format!(
            "{} cannot read back a publish, so an unknown outcome stays blocked",
            self.platform()
        ))
    }
}

/// The publishers available to one pipeline run, keyed by platform id.
#[derive(Default)]
pub struct PublisherSet<'a> {
    by_platform: BTreeMap<String, &'a dyn DestinationPublisher>,
}

impl<'a> PublisherSet<'a> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            by_platform: BTreeMap::new(),
        }
    }

    /// Add a publisher, replacing any previous one for the same platform.
    pub fn insert(&mut self, publisher: &'a dyn DestinationPublisher) {
        self.by_platform
            .insert(normalize_platform(publisher.platform()), publisher);
    }

    /// Add a publisher and return the set, for a builder chain.
    #[must_use]
    pub fn with(mut self, publisher: &'a dyn DestinationPublisher) -> Self {
        self.insert(publisher);
        self
    }

    #[must_use]
    pub fn get(&self, platform: &str) -> Option<&'a dyn DestinationPublisher> {
        self.by_platform.get(&normalize_platform(platform)).copied()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_platform.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_platform.is_empty()
    }

    /// The platforms this set can publish to, sorted.
    #[must_use]
    pub fn platforms(&self) -> Vec<&str> {
        self.by_platform.keys().map(String::as_str).collect()
    }
}
