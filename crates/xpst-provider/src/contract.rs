//! The canonical destination contract: what a provider is, what it can do, and
//! what it is allowed to answer.
//!
//! This module is the single vocabulary every destination adapter speaks. It
//! exists because the previous boundary (`xpst-pipeline::provider`) could not
//! express three facts a publishing engine has to know:
//!
//! * **What a destination can do before anything is sent.** There was no
//!   `capabilities()` and no `preflight()`, so a caller had to discover a
//!   platform's limits by attempting a publish and reading the failure. The
//!   documented consequence was a capability matrix that disagreed with itself
//!   (`docs/PLATFORM-CAPABILITY-MATRIX.md`): Instagram video takes a local file
//!   while Instagram feed images require a public URL, and a single
//!   "supports media" flag cannot say that. [`MediaTransportRule`] is declared
//!   **per modality** for exactly this reason.
//! * **That a request may have landed.** The old outcome set had no
//!   `Unconfirmed` variant, so a lost answer was reported as a failure and
//!   retried — the duplicate-post defect this workspace has shipped twice.
//!   [`ProviderOutcome::Unconfirmed`] carries the provider's own evidence
//!   ([`Unconfirmed`]) straight into the durable job record and back into
//!   [`DestinationPublisher::reconcile`].
//! * **That a post can be taken down.** There was no `delete()` at all, so
//!   `xpst delete` was a stub on every surface. [`DeleteOutcome`] distinguishes
//!   "the platform confirmed it is gone" from "this platform has no delete API"
//!   from "we could not find out" — three facts a boolean cannot carry.
//!
//! # Refusal is not failure
//!
//! A [`Refusal`] is a first-class typed value, never a variant of `Failed` and
//! never a silent truncation, default or downgrade. It carries a stable machine
//! code, the measured value against the limit when there is one, and an
//! actionable remediation. A caller that receives one knows nothing was sent.
//!
//! # Additive by construction
//!
//! `xpst-pipeline::provider::DestinationPublisher` stays in place until the
//! engine merge (M1.5) retires it. Nothing here depends on it and nothing there
//! depends on this, so both compile side by side and no existing caller breaks.

use std::path::PathBuf;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::unconfirmed::Unconfirmed;

/// Canonical lowercase platform identifier.
///
/// One spelling per platform, as data, so a log line, a JSON field and a
/// reconciliation query cannot disagree about what a destination is called.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformId {
    Bluesky,
    Youtube,
    X,
    Instagram,
    Threads,
    Facebook,
    Tiktok,
    Rumble,
    Linkedin,
}

impl PlatformId {
    /// Every platform this contract names, in declaration order.
    pub const ALL: [Self; 9] = [
        Self::Bluesky,
        Self::Youtube,
        Self::X,
        Self::Instagram,
        Self::Threads,
        Self::Facebook,
        Self::Tiktok,
        Self::Rumble,
        Self::Linkedin,
    ];

    /// The stable machine spelling, for JSON and log fields.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bluesky => "bluesky",
            Self::Youtube => "youtube",
            Self::X => "x",
            Self::Instagram => "instagram",
            Self::Threads => "threads",
            Self::Facebook => "facebook",
            Self::Tiktok => "tiktok",
            Self::Rumble => "rumble",
            Self::Linkedin => "linkedin",
        }
    }

    /// The spelling a person reads.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bluesky => "Bluesky",
            Self::Youtube => "YouTube",
            Self::X => "X",
            Self::Instagram => "Instagram",
            Self::Threads => "Threads",
            Self::Facebook => "Facebook",
            Self::Tiktok => "TikTok",
            Self::Rumble => "Rumble",
            Self::Linkedin => "LinkedIn",
        }
    }

    /// Parse a machine spelling. `None` for anything this contract does not
    /// name — a caller that guesses is a caller that publishes to the wrong
    /// account.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|platform| platform.as_str() == normalized)
    }
}

impl std::fmt::Display for PlatformId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

/// What a destination item is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    Text,
    Image,
    Video,
    Carousel,
}

impl ContentKind {
    /// The stable machine spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Video => "video",
            Self::Carousel => "carousel",
        }
    }
}

/// Who may see the post.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Public,
    Unlisted,
    Private,
    Draft,
}

impl Visibility {
    /// The stable machine spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Unlisted => "unlisted",
            Self::Private => "private",
            Self::Draft => "draft",
        }
    }
}

/// Where media bytes live.
///
/// Distinct by type, not by a string with a flag, so a URL-only provider can
/// never accidentally accept a local file path: the variant *is* the transport
/// decision, and [`MediaTransportRule`] is checked against it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSourceRef {
    /// Bytes on this machine, which the provider uploads itself.
    LocalFile { path: PathBuf },
    /// Bytes the platform fetches from a public URL.
    PublicUrl { url: String },
}

impl MediaSourceRef {
    /// Whether this source is a local file.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::LocalFile { .. })
    }

    /// Whether this source is a public URL.
    #[must_use]
    pub const fn is_public_url(&self) -> bool {
        matches!(self, Self::PublicUrl { .. })
    }

    /// Whether this source satisfies `rule`.
    ///
    /// The one place the transport decision is made, so a provider's
    /// `preflight` and its request builder cannot disagree.
    #[must_use]
    pub const fn satisfies(&self, rule: MediaTransportRule) -> bool {
        match rule {
            MediaTransportRule::None => true,
            MediaTransportRule::LocalFileOnly => self.is_local(),
            MediaTransportRule::PublicUrlOnly => self.is_public_url(),
            MediaTransportRule::LocalFileOrPublicUrl => true,
        }
    }
}

/// What a probe measured about one media item.
///
/// Every field is optional because "not measured" and "measured as zero" are
/// different facts: a provider that refuses on an unmeasured duration would
/// refuse a file it could have published.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaProbe {
    pub bytes: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_seconds: Option<f64>,
}

impl MediaProbe {
    /// Width divided by height, or `None` when either is unmeasured or zero.
    ///
    /// A zero dimension is unmeasured, not a landscape video — the same rule
    /// `xpst-core`'s classifier applies.
    #[must_use]
    pub fn aspect(&self) -> Option<f64> {
        match (self.width, self.height) {
            (Some(width), Some(height)) if width != 0 && height != 0 => {
                Some(f64::from(width) / f64::from(height))
            }
            _ => None,
        }
    }

    /// Whether the media is square or taller than wide.
    ///
    /// `None` when unmeasured, which is what makes a short-form decision
    /// ambiguous rather than guessed.
    #[must_use]
    pub fn is_vertical(&self) -> Option<bool> {
        match (self.width, self.height) {
            (Some(width), Some(height)) if width != 0 && height != 0 => Some(height >= width),
            _ => None,
        }
    }
}

/// One media item attached to an intent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaAttachment {
    pub source: MediaSourceRef,
    pub mime_type: Option<String>,
    pub alt_text: Option<String>,
    pub probe: MediaProbe,
    /// SHA-256 hex digest of the file bytes (or of the canonical URL for remote
    /// media). This is what makes a retry idempotent instead of duplicative.
    pub content_hash: String,
}

/// Video framing mode, for destinations that distinguish short-form from
/// long-form (YouTube).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoMode {
    Short,
    Long,
}

impl VideoMode {
    /// The stable machine spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Short => "short",
            Self::Long => "long",
        }
    }
}

/// Everything one provider needs to validate and publish one destination item.
///
/// Frozen at confirm time by the engine and immutable thereafter: a retry
/// publishes the intent that was confirmed, not one re-derived from a config
/// that may have changed underneath it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishIntent {
    /// Deterministic idempotency key: `"{platform}:{content_hash}"`.
    pub delivery_key: String,
    pub content_hash: String,
    pub content_kind: ContentKind,
    pub caption: String,
    pub title: Option<String>,
    pub visibility: Visibility,
    pub video_mode: Option<VideoMode>,
    pub media: Vec<MediaAttachment>,
    /// Target account handle or id, for cross-account duplicate and quota
    /// ledgers.
    pub account_id: String,
}

impl PublishIntent {
    /// The first media item, when there is one.
    #[must_use]
    pub fn primary_media(&self) -> Option<&MediaAttachment> {
        self.media.first()
    }

    /// The measured duration of the primary media, when it was measured.
    #[must_use]
    pub fn duration_seconds(&self) -> Option<f64> {
        self.primary_media()
            .and_then(|media| media.probe.duration_seconds)
    }
}

/// How a destination accepts media for one modality.
///
/// Declared per modality because the honest answer differs per modality on the
/// same platform: Instagram Reels take a local file over Meta's resumable
/// upload, while Instagram feed images must be fetched from a public HTTPS URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaTransportRule {
    /// The modality carries no media at all (text-only).
    None,
    /// The provider uploads the bytes itself; a URL is refused.
    LocalFileOnly,
    /// The platform fetches the bytes; a local path is refused.
    PublicUrlOnly,
    /// Either works.
    LocalFileOrPublicUrl,
}

impl MediaTransportRule {
    /// The stable machine spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::LocalFileOnly => "local_file_only",
            Self::PublicUrlOnly => "public_url_only",
            Self::LocalFileOrPublicUrl => "local_file_or_public_url",
        }
    }
}

/// One modality a destination supports, with its own limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModalityCapability {
    pub kind: ContentKind,
    pub transport: MediaTransportRule,
    pub max_items: usize,
    pub max_bytes: Option<u64>,
    pub max_duration_seconds: Option<u64>,
}

/// How a destination's write API is gated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessClass {
    /// Self-serve documented posting API.
    PublicApi,
    /// Documented API gated by review, audit, or a professional/Page account
    /// type.
    RestrictedApi,
    /// No write API; local export handoff only.
    ManualHandoff,
}

impl AccessClass {
    /// The stable machine spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PublicApi => "public_api",
            Self::RestrictedApi => "restricted_api",
            Self::ManualHandoff => "manual_handoff",
        }
    }
}

/// What a destination can do, as data.
///
/// A provider returns this without any network I/O, so a surface can render an
/// honest capability table and a preflight can refuse before a request is
/// built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub platform: PlatformId,
    pub display_name: String,
    pub access_class: AccessClass,
    pub max_caption_chars: usize,
    pub modalities: Vec<ModalityCapability>,
    pub supported_visibilities: Vec<Visibility>,
    pub supports_readback: bool,
    pub supports_delete: bool,
    /// The sentence that explains a gate a user has to clear (an app review, a
    /// Page role). Empty when there is none.
    pub gate_note: String,
}

impl ProviderCapabilities {
    /// The capability declared for `kind`, if the destination supports it.
    #[must_use]
    pub fn modality(&self, kind: ContentKind) -> Option<&ModalityCapability> {
        self.modalities.iter().find(|entry| entry.kind == kind)
    }

    /// Whether the destination supports `kind` at all.
    #[must_use]
    pub fn supports(&self, kind: ContentKind) -> bool {
        self.modality(kind).is_some()
    }

    /// Whether the destination accepts `visibility`.
    #[must_use]
    pub fn supports_visibility(&self, visibility: Visibility) -> bool {
        self.supported_visibilities.contains(&visibility)
    }
}

/// The stable machine code a [`Refusal`] carries.
///
/// A caller branches on this, never on the message: the message is for a human
/// and may be reworded, the code is the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    UnsupportedModality,
    PublicUrlRequired,
    CaptionTooLong,
    CaptionEmpty,
    TitleTooLong,
    TooManyMediaItems,
    MediaTooLarge,
    DurationExceeded,
    VideoModeAmbiguous,
    UnsupportedVisibility,
    CostCapExceeded,
    DuplicateAcrossAccounts,
    DailyCapExceeded,
    NotConfigured,
    NeedsAuth,
    PostingPaused,
    LivePublishDisabled,
}

impl RefusalCode {
    /// The stable machine spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedModality => "unsupported_modality",
            Self::PublicUrlRequired => "public_url_required",
            Self::CaptionTooLong => "caption_too_long",
            Self::CaptionEmpty => "caption_empty",
            Self::TitleTooLong => "title_too_long",
            Self::TooManyMediaItems => "too_many_media_items",
            Self::MediaTooLarge => "media_too_large",
            Self::DurationExceeded => "duration_exceeded",
            Self::VideoModeAmbiguous => "video_mode_ambiguous",
            Self::UnsupportedVisibility => "unsupported_visibility",
            Self::CostCapExceeded => "cost_cap_exceeded",
            Self::DuplicateAcrossAccounts => "duplicate_across_accounts",
            Self::DailyCapExceeded => "daily_cap_exceeded",
            Self::NotConfigured => "not_configured",
            Self::NeedsAuth => "needs_auth",
            Self::PostingPaused => "posting_paused",
            Self::LivePublishDisabled => "live_publish_disabled",
        }
    }
}

/// A local refusal: nothing was sent, and here is why.
///
/// `measured`/`limit` are the numbers when the refusal is about a limit, so a
/// surface can say "2,412 of 2,200 characters" instead of "too long".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub code: RefusalCode,
    pub message: String,
    pub measured: Option<u64>,
    pub limit: Option<u64>,
    pub remediation: Option<String>,
}

impl Refusal {
    /// A refusal with a code and a sentence.
    #[must_use]
    pub fn new(code: RefusalCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            measured: None,
            limit: None,
            remediation: None,
        }
    }

    /// Attach the measured value and the limit it exceeded.
    #[must_use]
    pub fn measured(mut self, measured: u64, limit: u64) -> Self {
        self.measured = Some(measured);
        self.limit = Some(limit);
        self
    }

    /// Attach the action that would make the request publishable.
    #[must_use]
    pub fn remediation(mut self, remediation: impl Into<String>) -> Self {
        self.remediation = Some(remediation.into());
        self
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

/// Why an attempt failed, and what a caller may do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// Transient transport or 5xx. Safe to retry **only** when nothing could
    /// have landed; a lost answer is [`ProviderOutcome::Unconfirmed`], not this.
    Retryable,
    /// The platform rejected the request (4xx policy or validation). Retrying
    /// cannot fix it.
    Permanent,
    /// The token was revoked or expired, or the credentials are invalid. A human
    /// must re-authenticate.
    ///
    /// Explicit, because the previous boundary collapsed this into `Permanent`
    /// and forced every caller to regex-match an error string to know when to
    /// prompt for re-auth.
    NeedsReauth,
}

impl FailureClass {
    /// The stable machine spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::Permanent => "permanent",
            Self::NeedsReauth => "needs_reauth",
        }
    }

    /// Whether a caller may retry without a read-back first.
    ///
    /// Only `Retryable` — and even then the caller must know nothing landed.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(self, Self::Retryable)
    }
}

/// What one publish attempt produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderOutcome {
    /// The platform confirmed creation with a real post id.
    Published {
        post_id: String,
        url: Option<String>,
    },
    /// The platform reported the content already exists. Never counted as a new
    /// publish.
    Duplicate {
        existing_post_id: Option<String>,
        url: Option<String>,
    },
    /// Refused locally, with zero network writes.
    Refused(Refusal),
    /// The platform throttled the account; the engine records a strike in
    /// `xpst-limits`.
    RateLimited {
        retry_after_ms: Option<i64>,
        detail: String,
    },
    /// The platform or a handoff deferred execution (a posting window, a manual
    /// handoff).
    Deferred {
        resume_after_ms: Option<i64>,
        detail: String,
    },
    /// The request failed and definitely did **not** create a post.
    Failed {
        class: FailureClass,
        code: String,
        detail: String,
    },
    /// The request was sent and the answer was lost: the post **may** have
    /// landed.
    ///
    /// Carries the provider's own evidence (a Bluesky `rkey`, an Instagram
    /// `container_id`, a YouTube upload session). The engine holds the lease and
    /// **must** call [`DestinationPublisher::reconcile`] before any retry.
    Unconfirmed {
        unconfirmed: Unconfirmed,
        detail: String,
    },
}

impl ProviderOutcome {
    /// Whether the platform confirmed a new post.
    #[must_use]
    pub const fn is_published(&self) -> bool {
        matches!(self, Self::Published { .. })
    }

    /// Whether the attempt may have landed and must be reconciled.
    #[must_use]
    pub const fn is_unconfirmed(&self) -> bool {
        matches!(self, Self::Unconfirmed { .. })
    }

    /// The post id the platform reported, when it reported one.
    #[must_use]
    pub fn post_id(&self) -> Option<&str> {
        match self {
            Self::Published { post_id, .. } => Some(post_id),
            Self::Duplicate {
                existing_post_id: Some(post_id),
                ..
            } => Some(post_id),
            _ => None,
        }
    }

    /// The refusal, when this outcome is one.
    #[must_use]
    pub const fn refusal(&self) -> Option<&Refusal> {
        match self {
            Self::Refused(refusal) => Some(refusal),
            _ => None,
        }
    }
}

/// What a read-back found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReconcileOutcome {
    /// Read-back proved the post landed.
    Found {
        post_id: String,
        url: Option<String>,
    },
    /// Read-back proved the post does **not** exist; a retry is safe.
    Absent,
    /// Read-back could not prove presence or absence. The destination stays
    /// unconfirmed and is never blind-retried.
    Unknown { detail: String },
}

impl ReconcileOutcome {
    /// A read-back that cannot answer.
    #[must_use]
    pub fn unknown(detail: impl Into<String>) -> Self {
        Self::Unknown {
            detail: detail.into(),
        }
    }

    /// Whether the post is proven present.
    #[must_use]
    pub const fn is_found(&self) -> bool {
        matches!(self, Self::Found { .. })
    }

    /// Whether a retry is proven safe.
    #[must_use]
    pub const fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
}

/// What a delete attempt produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteOutcome {
    /// The platform confirmed the post is gone (or answered 404, which is the
    /// same fact).
    Deleted,
    /// The platform's API does not support programmatic deletion.
    Unsupported,
    /// The delete could not be confirmed (network, 5xx, 401). The item may still
    /// be live, so the local record must not be tombstoned as gone.
    Pending,
}

impl DeleteOutcome {
    /// The stable machine spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deleted => "deleted",
            Self::Unsupported => "unsupported",
            Self::Pending => "pending",
        }
    }

    /// Whether the local record may be tombstoned.
    #[must_use]
    pub const fn is_deleted(self) -> bool {
        matches!(self, Self::Deleted)
    }
}

/// The result of one delete attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteReport {
    pub outcome: DeleteOutcome,
    pub post_id: String,
    pub detail: Option<String>,
}

impl DeleteReport {
    /// A confirmed delete.
    #[must_use]
    pub fn deleted(post_id: impl Into<String>) -> Self {
        Self {
            outcome: DeleteOutcome::Deleted,
            post_id: post_id.into(),
            detail: None,
        }
    }

    /// A platform with no delete API.
    #[must_use]
    pub fn unsupported(post_id: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            outcome: DeleteOutcome::Unsupported,
            post_id: post_id.into(),
            detail: Some(detail.into()),
        }
    }

    /// A delete that could not be confirmed.
    #[must_use]
    pub fn pending(post_id: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            outcome: DeleteOutcome::Pending,
            post_id: post_id.into(),
            detail: Some(detail.into()),
        }
    }
}

/// One publishing destination.
///
/// Implementors are adapters: they know how to put one intent on one platform
/// and nothing about pacing. The engine has already made the limits decision
/// before [`publish`](Self::publish) is called, and this trait has no way to
/// check a limit again — pacing lives in exactly one place.
#[async_trait]
pub trait DestinationPublisher: Send + Sync {
    /// The platform this adapter publishes to.
    fn platform(&self) -> PlatformId;

    /// What this destination can do. Pure, no network I/O.
    fn capabilities(&self) -> ProviderCapabilities;

    /// Pure local validation: zero network I/O.
    ///
    /// Enforces modality, transport rule, text and media limits, visibility and
    /// provider-specific policy **before** any write. A caller that gets `Ok`
    /// has a request the provider believes it can send.
    fn preflight(&self, intent: &PublishIntent) -> Result<(), Refusal>;

    /// Execute one publish attempt.
    ///
    /// The caller guarantees that preflight, the live-publish guard, the
    /// anti-bot window, the `xpst-limits` claim and the durable lease have all
    /// already succeeded.
    async fn publish(&self, intent: &PublishIntent) -> ProviderOutcome;

    /// Read back whether an `Unconfirmed` attempt landed, or verify an existing
    /// `post_id`.
    ///
    /// The default is `Unknown`, which is the honest answer for an adapter with
    /// no read-only lookup and the safe one: an outcome nobody can verify stays
    /// blocked rather than being retried.
    async fn reconcile(
        &self,
        delivery_key: &str,
        unconfirmed: Option<&Unconfirmed>,
        known_post_id: Option<&str>,
    ) -> ReconcileOutcome {
        let _ = (delivery_key, unconfirmed, known_post_id);
        ReconcileOutcome::unknown(format!(
            "{} has no readback implementation",
            self.platform().as_str()
        ))
    }

    /// Attempt platform-side deletion of a previously recorded `post_id`.
    ///
    /// The default is `Unsupported`, which is the truth for a platform with no
    /// delete API and never a claim that the post is gone.
    async fn delete(&self, post_id: &str) -> DeleteReport {
        DeleteReport::unsupported(
            post_id,
            format!("{} does not expose a delete API", self.platform().as_str()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities() -> ProviderCapabilities {
        ProviderCapabilities {
            platform: PlatformId::Youtube,
            display_name: "YouTube".to_owned(),
            access_class: AccessClass::PublicApi,
            max_caption_chars: 5_000,
            modalities: vec![ModalityCapability {
                kind: ContentKind::Video,
                transport: MediaTransportRule::LocalFileOnly,
                max_items: 1,
                max_bytes: Some(256 * 1024 * 1024 * 1024),
                max_duration_seconds: Some(43_200),
            }],
            supported_visibilities: vec![Visibility::Public, Visibility::Unlisted],
            supports_readback: true,
            supports_delete: true,
            gate_note: String::new(),
        }
    }

    #[test]
    fn platform_spellings_round_trip_and_linkedin_is_present() {
        for platform in PlatformId::ALL {
            assert_eq!(
                PlatformId::parse(platform.as_str()),
                Some(platform),
                "{} must parse back to itself",
                platform.as_str()
            );
        }
        assert_eq!(PlatformId::Linkedin.as_str(), "linkedin");
        assert_eq!(PlatformId::Linkedin.label(), "LinkedIn");
        assert_eq!(PlatformId::parse("  LINKEDIN "), Some(PlatformId::Linkedin));
        assert_eq!(PlatformId::parse("myspace"), None);
    }

    #[test]
    fn a_transport_rule_is_checked_against_the_source_variant() {
        let local = MediaSourceRef::LocalFile {
            path: PathBuf::from("/tmp/clip.mp4"),
        };
        let remote = MediaSourceRef::PublicUrl {
            url: "https://cdn.example/clip.mp4".to_owned(),
        };
        assert!(local.satisfies(MediaTransportRule::LocalFileOnly));
        assert!(!remote.satisfies(MediaTransportRule::LocalFileOnly));
        assert!(remote.satisfies(MediaTransportRule::PublicUrlOnly));
        assert!(!local.satisfies(MediaTransportRule::PublicUrlOnly));
        assert!(local.satisfies(MediaTransportRule::LocalFileOrPublicUrl));
        assert!(remote.satisfies(MediaTransportRule::LocalFileOrPublicUrl));
        assert!(local.satisfies(MediaTransportRule::None));
    }

    #[test]
    fn a_zero_dimension_is_unmeasured_not_landscape() {
        let unmeasured = MediaProbe {
            width: Some(0),
            height: Some(1920),
            ..MediaProbe::default()
        };
        assert_eq!(unmeasured.aspect(), None);
        assert_eq!(unmeasured.is_vertical(), None);

        let vertical = MediaProbe {
            width: Some(1080),
            height: Some(1920),
            ..MediaProbe::default()
        };
        assert_eq!(vertical.is_vertical(), Some(true));
        assert!((vertical.aspect().expect("an aspect") - 0.5625).abs() < 1e-9);
    }

    #[test]
    fn capabilities_answer_modality_and_visibility_questions() {
        let caps = capabilities();
        assert!(caps.supports(ContentKind::Video));
        assert!(!caps.supports(ContentKind::Text));
        assert!(caps.supports_visibility(Visibility::Public));
        assert!(!caps.supports_visibility(Visibility::Draft));
        assert_eq!(
            caps.modality(ContentKind::Video)
                .expect("a video modality")
                .transport,
            MediaTransportRule::LocalFileOnly
        );
    }

    #[test]
    fn a_refusal_carries_its_numbers_and_renders_its_code() {
        let refusal = Refusal::new(RefusalCode::CaptionTooLong, "too long")
            .measured(2_412, 2_200)
            .remediation("shorten the caption");
        assert_eq!(refusal.measured, Some(2_412));
        assert_eq!(refusal.limit, Some(2_200));
        assert_eq!(refusal.to_string(), "caption_too_long: too long");
        assert_eq!(refusal.code.as_str(), "caption_too_long");
    }

    #[test]
    fn failure_classes_say_who_may_retry() {
        assert!(FailureClass::Retryable.is_retryable());
        assert!(!FailureClass::Permanent.is_retryable());
        assert!(!FailureClass::NeedsReauth.is_retryable());
        assert_eq!(FailureClass::NeedsReauth.as_str(), "needs_reauth");
    }

    #[test]
    fn an_outcome_reports_its_post_id_and_refusal() {
        let published = ProviderOutcome::Published {
            post_id: "abc".to_owned(),
            url: None,
        };
        assert!(published.is_published());
        assert_eq!(published.post_id(), Some("abc"));
        assert!(!published.is_unconfirmed());

        let duplicate = ProviderOutcome::Duplicate {
            existing_post_id: Some("abc".to_owned()),
            url: None,
        };
        assert!(!duplicate.is_published());
        assert_eq!(duplicate.post_id(), Some("abc"));

        let refused = ProviderOutcome::Refused(Refusal::new(
            RefusalCode::UnsupportedModality,
            "no text posts",
        ));
        assert_eq!(
            refused.refusal().map(|refusal| refusal.code),
            Some(RefusalCode::UnsupportedModality)
        );
    }

    #[test]
    fn delete_outcomes_distinguish_gone_from_unknown_from_impossible() {
        assert!(DeleteReport::deleted("1").outcome.is_deleted());
        assert!(!DeleteReport::pending("1", "timeout").outcome.is_deleted());
        assert!(!DeleteReport::unsupported("1", "no api")
            .outcome
            .is_deleted());
        assert_eq!(DeleteOutcome::Unsupported.as_str(), "unsupported");
    }

    #[test]
    fn reconcile_outcomes_answer_presence_and_safety() {
        assert!(ReconcileOutcome::Absent.is_absent());
        assert!(!ReconcileOutcome::Absent.is_found());
        assert!(ReconcileOutcome::Found {
            post_id: "1".to_owned(),
            url: None
        }
        .is_found());
        assert!(!ReconcileOutcome::unknown("no readback").is_absent());
    }

    #[test]
    fn an_intent_exposes_its_primary_media_and_duration() {
        let intent = PublishIntent {
            delivery_key: "youtube:abc".to_owned(),
            content_hash: "abc".to_owned(),
            content_kind: ContentKind::Video,
            caption: "hello".to_owned(),
            title: None,
            visibility: Visibility::Public,
            video_mode: Some(VideoMode::Short),
            media: vec![MediaAttachment {
                source: MediaSourceRef::LocalFile {
                    path: PathBuf::from("/tmp/clip.mp4"),
                },
                mime_type: Some("video/mp4".to_owned()),
                alt_text: None,
                probe: MediaProbe {
                    duration_seconds: Some(120.0),
                    ..MediaProbe::default()
                },
                content_hash: "abc".to_owned(),
            }],
            account_id: "default".to_owned(),
        };
        assert_eq!(intent.duration_seconds(), Some(120.0));
        assert!(intent.primary_media().is_some());
        assert_eq!(VideoMode::Short.as_str(), "short");
    }
}
