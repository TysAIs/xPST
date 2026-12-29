//! What this destination can and cannot do, declared before anything is sent.
//!
//! The declaration exists so a caller can answer "can Facebook take this?"
//! without attempting a publish. Two shapes are served from the same numbers:
//!
//! * [`declaration`] — this crate's own view, used by the publisher and its
//!   tests;
//! * [`provider_capabilities`] — the canonical
//!   [`xpst_provider::contract::ProviderCapabilities`] the engine's
//!   `DestinationPublisher` boundary speaks, so the adapter that wires this
//!   crate in (the successor card) has nothing to re-derive.
//!
//! # Page-scoped, and honest about it
//!
//! Facebook is a **Page-scoped** destination. The Graph API publishes as a Page
//! — personal profiles have no publishing API at all — so the declaration says
//! so in words a person can act on, and the publisher refuses to guess between
//! several Pages.
//!
//! # Only `video` is declared
//!
//! The Python manifest declares `content: ("video",)` and the content contract
//! (`xpst_core::content::DESTINATION_CONTENT_PROFILES`) declares `video` only.
//! The photo and text publisher methods exist on this crate, but they are not
//! declared in the content contract — declaring a content type the engine
//! cannot publish is exactly the gap that contract exists to prevent. So
//! [`provider_capabilities`] lists the `Video` modality only.

use xpst_provider::contract::{
    AccessClass, ContentKind, MediaTransportRule, ModalityCapability, PlatformId,
    ProviderCapabilities, Visibility,
};

use crate::limits;
use crate::media::MediaSource;

/// How a content kind gets its bytes to Facebook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRequirement {
    /// The post carries no media at all (a text post).
    None,
    /// The bytes can be uploaded (multipart `source`) or fetched from a URL
    /// (`file_url` for video, `url` for a photo).
    LocalFileOrUrl,
}

impl MediaRequirement {
    /// Whether this requirement can carry that source.
    #[must_use]
    pub fn accepts(self, source: &MediaSource) -> bool {
        match self {
            Self::None => false,
            // Both a local file and a public URL are carried: the local file as
            // a multipart `source` part, the URL as `file_url`/`url`.
            Self::LocalFileOrUrl => {
                let _ = source;
                true
            }
        }
    }
}

/// Facebook Page's publishing capability, as data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityDeclaration {
    pub platform: &'static str,
    pub display_name: &'static str,
    /// Video: local multipart upload or `file_url`.
    pub video_source: MediaRequirement,
    /// Photo: local multipart upload or `url`. The publisher supports it; the
    /// content contract does not declare it yet.
    pub photo_source: MediaRequirement,
    /// Text: no media at all. The publisher supports it; the content contract
    /// does not declare it yet.
    pub text_source: MediaRequirement,
    pub max_caption_chars: usize,
    pub max_video_duration_seconds: u64,
    pub max_video_bytes: u64,
    /// One sentence on the access gate, so a caller knows this is not a
    /// self-serve API.
    pub note: &'static str,
}

/// The declaration for this provider.
#[must_use]
pub fn declaration() -> CapabilityDeclaration {
    CapabilityDeclaration {
        platform: limits::PLATFORM,
        display_name: "Facebook Page",
        video_source: MediaRequirement::LocalFileOrUrl,
        photo_source: MediaRequirement::LocalFileOrUrl,
        text_source: MediaRequirement::None,
        max_caption_chars: limits::MAX_CAPTION_LENGTH,
        max_video_duration_seconds: limits::MAX_VIDEO_DURATION_SECONDS,
        max_video_bytes: limits::MAX_VIDEO_BYTES,
        note: "Facebook Page publishing needs a Meta app with pages_manage_posts and \
               pages_show_list, app review for the Pages API, and a Page you administer; \
               personal profiles have no publishing API and are never used. Posting is gated, \
               not self-serve.",
    }
}

/// The canonical capability document for the engine's provider boundary.
///
/// `AccessClass::RestrictedApi` is class B in
/// `docs/PLATFORM-CAPABILITY-MATRIX.md` §2: a Meta app plus
/// `pages_manage_posts`, with app review. `supports_readback` and
/// `supports_delete` are both true because the Graph API exposes
/// `GET /<page-id>/feed` (the read-back a lost publish answer is reconciled
/// against) and `DELETE /<post-id>` (the Python uploader deletes through it).
///
/// Only the `Video` modality is declared: the Python manifest's
/// `content: ("video",)` and the content contract's `declared: &[Video]` are
/// the contract, and the photo/text publisher methods are not declared there.
#[must_use]
pub fn provider_capabilities() -> ProviderCapabilities {
    let declaration = declaration();
    ProviderCapabilities {
        platform: PlatformId::Facebook,
        display_name: declaration.display_name.to_owned(),
        access_class: AccessClass::RestrictedApi,
        max_caption_chars: declaration.max_caption_chars,
        modalities: vec![ModalityCapability {
            kind: ContentKind::Video,
            transport: MediaTransportRule::LocalFileOrPublicUrl,
            max_items: 1,
            max_bytes: Some(declaration.max_video_bytes),
            max_duration_seconds: Some(declaration.max_video_duration_seconds),
        }],
        supported_visibilities: vec![Visibility::Public],
        supports_readback: true,
        supports_delete: true,
        gate_note: declaration.note.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_declaration_accepts_both_a_local_file_and_a_url_for_video() {
        let local = MediaSource::LocalFile(PathBuf::from("/tmp/clip.mp4"));
        let url = MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string());
        assert!(declaration().video_source.accepts(&local));
        assert!(declaration().video_source.accepts(&url));
    }

    #[test]
    fn the_declaration_reports_the_python_numbers() {
        let declaration = declaration();
        assert_eq!(declaration.max_caption_chars, 63_206);
        assert_eq!(declaration.max_video_duration_seconds, 14_400);
        assert_eq!(declaration.max_video_bytes, 10 * 1024 * 1024 * 1024);
    }

    #[test]
    fn the_canonical_capability_document_matches_the_contract() {
        let capabilities = provider_capabilities();
        assert_eq!(capabilities.platform, PlatformId::Facebook);
        assert_eq!(capabilities.access_class, AccessClass::RestrictedApi);
        assert_eq!(capabilities.max_caption_chars, 63_206);
        assert!(capabilities.supports_readback);
        assert!(capabilities.supports_delete);
        assert!(capabilities.gate_note.contains("pages_manage_posts"));
        assert!(capabilities.gate_note.contains("Meta app"));
        assert!(capabilities.gate_note.contains("app review"));
        assert!(capabilities.gate_note.contains("personal profiles"));
        assert!(capabilities.supports(ContentKind::Video));
        // The content contract declares video only; do not over-claim.
        assert!(!capabilities.supports(ContentKind::Image));
        assert!(!capabilities.supports(ContentKind::Text));
        assert!(!capabilities.supports(ContentKind::Carousel));
        assert!(capabilities.supports_visibility(Visibility::Public));

        let video = capabilities
            .modality(ContentKind::Video)
            .expect("video modality");
        assert_eq!(video.transport, MediaTransportRule::LocalFileOrPublicUrl);
        assert_eq!(video.max_items, 1);
        assert_eq!(video.max_bytes, Some(10 * 1024 * 1024 * 1024));
        assert_eq!(video.max_duration_seconds, Some(14_400));
    }
}
