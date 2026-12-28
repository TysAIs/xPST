//! What this destination can and cannot do, declared before anything is sent.
//!
//! The declaration exists so a caller can answer "can Threads take this?"
//! without attempting a publish. The case that motivated it: the Threads API
//! fetches media from a public URL and has no upload endpoint, so a local file
//! can never be published there — and learning that after a container was
//! created, as a provider error, is both expensive and confusing. Asking the
//! declaration first produces the refusal at planning time, in words that name
//! the alternative.
//!
//! Two shapes are served from the same numbers:
//!
//! * [`declaration`] — this crate's own view, used by the publisher and its
//!   tests;
//! * [`provider_capabilities`] — the canonical
//!   [`xpst_provider::contract::ProviderCapabilities`] the engine's
//!   `DestinationPublisher` boundary speaks, so the adapter that wires this
//!   crate in (the successor card) has nothing to re-derive.

use crate::error::Refusal;
use xpst_provider::contract::{
    AccessClass, ContentKind, MediaTransportRule, ModalityCapability, PlatformId,
    ProviderCapabilities, Visibility,
};

use crate::limits;
use crate::media::MediaSource;

/// How a content kind gets its bytes to Threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRequirement {
    /// The post carries no media at all (a text post).
    None,
    /// Meta fetches the media itself; only a public URL works.
    PublicUrlOnly,
}

impl MediaRequirement {
    /// Whether this requirement can carry that source.
    #[must_use]
    pub fn accepts(self, source: &MediaSource) -> bool {
        match self {
            Self::None => false,
            Self::PublicUrlOnly => source.public_url().is_some(),
        }
    }
}

/// Threads' publishing capability, as data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityDeclaration {
    pub platform: &'static str,
    pub display_name: &'static str,
    /// Text posts: no media at all.
    pub text_source: MediaRequirement,
    /// Video: public URL only.
    pub video_source: MediaRequirement,
    pub max_text_chars: usize,
    pub max_video_duration_seconds: u64,
    pub max_video_bytes: u64,
    pub max_posts_per_day: u32,
    /// One sentence on the access gate, so a caller knows this is not a
    /// self-serve API.
    pub note: &'static str,
}

/// The declaration for this provider.
#[must_use]
pub fn declaration() -> CapabilityDeclaration {
    CapabilityDeclaration {
        platform: limits::PLATFORM,
        display_name: "Threads",
        text_source: MediaRequirement::None,
        video_source: MediaRequirement::PublicUrlOnly,
        max_text_chars: limits::max_text_chars(),
        max_video_duration_seconds: limits::MAX_VIDEO_DURATION_SECONDS,
        max_video_bytes: limits::MAX_VIDEO_BYTES,
        max_posts_per_day: limits::MAX_POSTS_PER_DAY,
        note: "Threads publishing needs a Meta app with the threads_content_publish permission \
               and a Threads account added as a tester or through app review; posting is gated, \
               not self-serve.",
    }
}

/// The refusal for asking this destination to publish a local video file.
///
/// Public because the preflight surfaces (CLI, HTTP, MCP) must reach the same
/// sentence without going through a publisher. Delegates to the shared planner
/// rule ([`crate::limits::local_file_refusal`]) so the code (`THREADS_NEEDS_URL`)
/// and the sentence (`THREADS_PUBLIC_URL_REQUIREMENT`) are the ones the
/// preflight plan and the Python uploader report.
#[must_use]
pub fn local_video_refusal(source: &MediaSource) -> Option<Refusal> {
    crate::limits::local_file_refusal(source)
}

/// The canonical capability document for the engine's provider boundary.
///
/// `AccessClass::RestrictedApi` is class B in
/// `docs/PLATFORM-CAPABILITY-MATRIX.md` §2: a Meta app plus
/// `threads_content_publish`, with the same review burden as Instagram.
/// `supports_readback` and `supports_delete` are both true because the Graph API
/// exposes `GET /<media-id>` and `DELETE /<media-id>` (the Python uploader
/// deletes through it).
#[must_use]
pub fn provider_capabilities() -> ProviderCapabilities {
    let declaration = declaration();
    ProviderCapabilities {
        platform: PlatformId::Threads,
        display_name: declaration.display_name.to_owned(),
        access_class: AccessClass::RestrictedApi,
        max_caption_chars: declaration.max_text_chars,
        modalities: vec![
            ModalityCapability {
                kind: ContentKind::Text,
                transport: MediaTransportRule::None,
                max_items: 0,
                max_bytes: None,
                max_duration_seconds: None,
            },
            ModalityCapability {
                kind: ContentKind::Video,
                transport: MediaTransportRule::PublicUrlOnly,
                max_items: 1,
                max_bytes: Some(declaration.max_video_bytes),
                max_duration_seconds: Some(declaration.max_video_duration_seconds),
            },
        ],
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
    fn the_declaration_refuses_a_local_video_and_explains_why() {
        let refusal = local_video_refusal(&MediaSource::LocalFile(PathBuf::from("/tmp/clip.mp4")))
            .expect("a local video must be refused by the declaration");
        assert_eq!(refusal.code, "THREADS_NEEDS_URL");
        assert!(refusal.message.contains("public server"));
        assert!(refusal.message.contains("Threads app"));
    }

    #[test]
    fn a_public_video_url_is_accepted_by_the_declaration() {
        let source = MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string());
        assert!(local_video_refusal(&source).is_none());
    }

    #[test]
    fn the_declaration_reports_the_documented_numbers() {
        let declaration = declaration();
        assert_eq!(declaration.max_text_chars, 500);
        assert_eq!(declaration.max_video_duration_seconds, 300);
        assert_eq!(declaration.max_video_bytes, 1024 * 1024 * 1024);
        assert_eq!(declaration.max_posts_per_day, 250);
    }

    #[test]
    fn the_canonical_capability_document_matches_the_contract() {
        let capabilities = provider_capabilities();
        assert_eq!(capabilities.platform, PlatformId::Threads);
        assert_eq!(capabilities.access_class, AccessClass::RestrictedApi);
        assert_eq!(capabilities.max_caption_chars, 500);
        assert!(capabilities.supports_readback);
        assert!(capabilities.supports_delete);
        assert!(capabilities.gate_note.contains("threads_content_publish"));
        assert!(capabilities.gate_note.contains("Meta app"));
        assert!(capabilities.supports(ContentKind::Text));
        assert!(capabilities.supports(ContentKind::Video));
        assert!(!capabilities.supports(ContentKind::Image));
        assert!(!capabilities.supports(ContentKind::Carousel));
        assert!(capabilities.supports_visibility(Visibility::Public));

        let text = capabilities
            .modality(ContentKind::Text)
            .expect("text modality");
        assert_eq!(text.transport, MediaTransportRule::None);
        assert_eq!(text.max_items, 0);

        let video = capabilities
            .modality(ContentKind::Video)
            .expect("video modality");
        assert_eq!(video.transport, MediaTransportRule::PublicUrlOnly);
        assert_eq!(video.max_items, 1);
        assert_eq!(video.max_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(video.max_duration_seconds, Some(300));
    }
}
