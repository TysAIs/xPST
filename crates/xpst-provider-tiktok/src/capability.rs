//! What this destination can and cannot do, declared before anything is sent.
//!
//! The declaration exists so a caller can answer "can TikTok take this?"
//! without attempting a publish. Two shapes are served from the same numbers:
//!
//! * [`declaration`] — this crate's own view, used by the publisher and its
//!   tests;
//! * [`provider_capabilities`] — the canonical
//!   [`xpst_provider::contract::ProviderCapabilities`] the engine's
//!   `DestinationPublisher` boundary speaks, so the adapter that wires this
//!   crate in (the successor card) has nothing to re-derive.
//!
//! # Two access classes, one field
//!
//! `docs/PLATFORM-CAPABILITY-MATRIX.md` §2 classifies TikTok twice: **A** for
//! inbox drafts (no audit; the creator finishes in the app) and **B** for
//! public Direct Post (`video.publish` scope **and a compliance audit**;
//! unaudited clients publish private-only). [`ProviderCapabilities`] carries a
//! single `access_class`, so it reports the stricter one — `RestrictedApi` (B)
//! — and the gate note states the split. [`CapabilityDeclaration`] carries both
//! classes explicitly so a surface that knows which route it is planning can
//! say the right thing.
//!
//! # Delete is not supported, and that is a fact about the API
//!
//! The TikTok Content Posting API has **no delete endpoint** (verified August
//! 2026 in the Python reference's docstring). The Python uploader deletes
//! through the `www.tiktok.com` web session (a cookie jar) or the browser
//! publisher; this crate has no browser automation and no cookie transport, so
//! [`crate::Publisher::delete`] refuses with `TIKTOK_DELETE_UNSUPPORTED` and
//! sends nothing. `supports_delete` is `false` for the same reason.
//!
//! # Only `video` is declared
//!
//! The Python manifest declares `content: ("video",)` and the content contract
//! (`xpst_core::content::DESTINATION_CONTENT_PROFILES`) declares `video` only.
//! TikTok has no carousel path in this crate and no text or image post.

use xpst_provider::contract::{
    AccessClass, ContentKind, MediaTransportRule, ModalityCapability, PlatformId,
    ProviderCapabilities, Visibility,
};

use crate::limits;
use crate::media::MediaSource;

/// How a content kind gets its bytes to TikTok.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRequirement {
    /// The bytes are uploaded (`FILE_UPLOAD`): a local file only. A public URL
    /// would need `PULL_FROM_URL` and a verified domain, which this crate does
    /// not implement.
    LocalFileOnly,
}

impl MediaRequirement {
    /// Whether this requirement can carry that source.
    #[must_use]
    pub fn accepts(self, source: &MediaSource) -> bool {
        match self {
            Self::LocalFileOnly => source.local_path().is_some(),
        }
    }
}

/// TikTok's publishing capability, as data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityDeclaration {
    pub platform: &'static str,
    pub display_name: &'static str,
    /// Video: local `FILE_UPLOAD` only.
    pub video_source: MediaRequirement,
    pub max_caption_chars: usize,
    pub max_title_chars: usize,
    pub max_video_duration_seconds: u64,
    pub max_video_bytes: u64,
    pub rate_limit_per_min: u32,
    /// The matrix's class for the inbox-draft route: **A** (no audit).
    pub draft_access_class: AccessClass,
    /// The matrix's class for public Direct Post: **B** (scope + audit).
    pub direct_post_access_class: AccessClass,
    /// Whether the Content Posting API offers a delete endpoint. It does not.
    pub supports_delete: bool,
    /// One sentence on the access gate, so a caller knows this is not a
    /// self-serve API.
    pub note: &'static str,
}

/// The declaration for this provider.
#[must_use]
pub fn declaration() -> CapabilityDeclaration {
    CapabilityDeclaration {
        platform: limits::PLATFORM,
        display_name: "TikTok",
        video_source: MediaRequirement::LocalFileOnly,
        max_caption_chars: limits::max_caption_chars(),
        max_title_chars: limits::TITLE_MAX_CHARS,
        max_video_duration_seconds: limits::MAX_VIDEO_DURATION_SECONDS,
        max_video_bytes: limits::MAX_VIDEO_BYTES,
        rate_limit_per_min: limits::RATE_LIMIT_PER_MIN,
        draft_access_class: AccessClass::PublicApi,
        direct_post_access_class: AccessClass::RestrictedApi,
        supports_delete: false,
        note: "TikTok publishing needs a TikTok developer app with the video.publish scope and a \
               compliance audit for public Direct Post (unaudited clients publish privately \
               only); inbox drafts need only video.upload and no audit, and the creator finishes \
               the post in the app. The Content Posting API has no delete endpoint.",
    }
}

/// The canonical capability document for the engine's provider boundary.
///
/// `AccessClass::RestrictedApi` is class B in
/// `docs/PLATFORM-CAPABILITY-MATRIX.md` §2: a TikTok developer app plus
/// `video.publish` and a compliance audit for public Direct Post. The inbox
/// draft route is class A and is named in the gate note.
///
/// `supports_readback` is true because `POST /v2/post/publish/status/fetch/`
/// reads a publish back by `publish_id` (the read-back a lost answer is
/// reconciled against). `supports_delete` is false because the Content Posting
/// API has no delete endpoint.
///
/// Only the `Video` modality is declared: the Python manifest's
/// `content: ("video",)` and the content contract's `declared: &[Video]` are
/// the contract.
#[must_use]
pub fn provider_capabilities() -> ProviderCapabilities {
    let declaration = declaration();
    ProviderCapabilities {
        platform: PlatformId::Tiktok,
        display_name: declaration.display_name.to_owned(),
        access_class: AccessClass::RestrictedApi,
        max_caption_chars: declaration.max_caption_chars,
        modalities: vec![ModalityCapability {
            kind: ContentKind::Video,
            transport: MediaTransportRule::LocalFileOnly,
            max_items: 1,
            max_bytes: Some(declaration.max_video_bytes),
            max_duration_seconds: Some(declaration.max_video_duration_seconds),
        }],
        supported_visibilities: vec![Visibility::Public, Visibility::Private],
        supports_readback: true,
        supports_delete: false,
        gate_note: declaration.note.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_declaration_accepts_a_local_file_and_refuses_a_url() {
        let local = MediaSource::LocalFile(PathBuf::from("/tmp/clip.mp4"));
        let url = MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string());
        assert!(declaration().video_source.accepts(&local));
        assert!(!declaration().video_source.accepts(&url));
    }

    #[test]
    fn the_declaration_reports_the_python_numbers() {
        let declaration = declaration();
        assert_eq!(declaration.max_caption_chars, 2200);
        assert_eq!(declaration.max_title_chars, 150);
        assert_eq!(declaration.max_video_duration_seconds, 600);
        assert_eq!(declaration.max_video_bytes, 1024 * 1024 * 1024);
        assert_eq!(declaration.rate_limit_per_min, 6);
    }

    #[test]
    fn the_declaration_states_both_access_classes_and_no_delete() {
        let declaration = declaration();
        assert_eq!(declaration.draft_access_class, AccessClass::PublicApi);
        assert_eq!(
            declaration.direct_post_access_class,
            AccessClass::RestrictedApi
        );
        assert!(!declaration.supports_delete);
        assert!(declaration.note.contains("video.publish"));
        assert!(declaration.note.contains("audit"));
        assert!(declaration.note.contains("video.upload"));
        assert!(declaration.note.contains("no delete endpoint"));
    }

    #[test]
    fn the_canonical_capability_document_matches_the_contract() {
        let capabilities = provider_capabilities();
        assert_eq!(capabilities.platform, PlatformId::Tiktok);
        assert_eq!(capabilities.access_class, AccessClass::RestrictedApi);
        assert_eq!(capabilities.max_caption_chars, 2200);
        assert!(capabilities.supports_readback);
        assert!(!capabilities.supports_delete);
        assert!(capabilities.gate_note.contains("video.publish"));
        assert!(capabilities.gate_note.contains("audit"));
        assert!(capabilities.gate_note.contains("inbox drafts"));
        assert!(capabilities.supports(ContentKind::Video));
        // The content contract declares video only; do not over-claim.
        assert!(!capabilities.supports(ContentKind::Image));
        assert!(!capabilities.supports(ContentKind::Text));
        assert!(!capabilities.supports(ContentKind::Carousel));
        assert!(capabilities.supports_visibility(Visibility::Public));
        assert!(capabilities.supports_visibility(Visibility::Private));
        assert!(!capabilities.supports_visibility(Visibility::Unlisted));

        let video = capabilities
            .modality(ContentKind::Video)
            .expect("video modality");
        assert_eq!(video.transport, MediaTransportRule::LocalFileOnly);
        assert_eq!(video.max_items, 1);
        assert_eq!(video.max_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(video.max_duration_seconds, Some(600));
    }
}
