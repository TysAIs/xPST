//! What this destination can and cannot do, declared before anything is sent.
//!
//! The declaration exists so a caller can answer "can Rumble take this?"
//! without attempting a publish. Two shapes are served from the same numbers:
//!
//! * [`declaration`] — this crate's own view, used by the publisher and its
//!   tests;
//! * [`provider_capabilities`] — the canonical
//!   [`xpst_provider::contract::ProviderCapabilities`] the engine's
//!   `DestinationPublisher` boundary speaks, so the adapter that wires this
//!   crate in (the successor card) has nothing to re-derive.
//!
//! # Access class: D shipped as handoff, a partner path when keyed
//!
//! `docs/PLATFORM-CAPABILITY-MATRIX.md` §2 classifies Rumble as **D, shipped as
//! handoff in the Python engine** (a **B/C** partner path exists when a key is
//! configured). [`ProviderCapabilities`] carries a single `access_class`, so it
//! reports the one that ships without a key — `AccessClass::ManualHandoff` —
//! and the gate note states the partner split. [`CapabilityDeclaration`] carries
//! both classes explicitly so a surface that knows which path it is planning
//! can say the right thing.
//!
//! # Integration-uncertain by design
//!
//! Rumble's upload API is partner-gated with no self-serve developer console
//! comparable to Meta's or Google's. The engine declares the capability and
//! both paths, but does not advertise Rumble as ready until one live upload
//! succeeds: `integration` is `integration_uncertain` and `verified_live` is
//! `false` until a maintainer flips [`crate::publish::LIVE_VERIFIED`].
//!
//! # Only `video` is declared
//!
//! The Python manifest declares `content: ("video",)` and the content contract
//! (`xpst_core::content::DESTINATION_CONTENT_PROFILES`) declares `video` only.
//! Rumble is a long-form video platform: no image, carousel or text path.

use xpst_provider::contract::{
    AccessClass, ContentKind, MediaTransportRule, ModalityCapability, PlatformId,
    ProviderCapabilities, Visibility,
};

use crate::error::INTEGRATION_UNCERTAIN;
use crate::limits;
use crate::media::MediaSource;
use crate::publish::{DEFAULT_UPLOAD_PAGE_URL, LIVE_VERIFIED};

/// How a content kind gets its bytes to Rumble.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRequirement {
    /// The bytes are uploaded as the multipart `video` part (or copied into the
    /// handoff directory). A public URL is refused: the partner endpoint takes
    /// the bytes, and the Python reference has no URL path either.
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

/// Rumble's publishing capability, as data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityDeclaration {
    pub platform: &'static str,
    pub display_name: &'static str,
    /// Video: local file only.
    pub video_source: MediaRequirement,
    /// The longest title the partner upload takes (the caption's first line is
    /// cut to this many characters, never refused).
    pub max_title_chars: usize,
    /// The caption ceiling, when the shared table declares one. `None` for
    /// Rumble: `xpst_core::content::text_limit("rumble")` has no row.
    pub max_caption_chars: Option<usize>,
    /// The duration ceiling, when the shared envelope declares one. `None`:
    /// Rumble's limits are per-plan and the API is partner-gated.
    pub max_video_duration_seconds: Option<u64>,
    /// The size ceiling, when the shared envelope declares one. `None` for the
    /// same reason.
    pub max_video_bytes: Option<u64>,
    /// The matrix's class for the path that ships without a key: **D**,
    /// manual handoff.
    pub handoff_access_class: AccessClass,
    /// The matrix's class for the partner upload API when a key is configured:
    /// **B/C**, partner-gated.
    pub partner_access_class: AccessClass,
    /// Always `integration_uncertain` until one live upload succeeds.
    pub integration: &'static str,
    /// Whether a maintainer has recorded one successful live upload.
    pub verified_live: bool,
    /// Whether the manual-handoff path exists (it always does).
    pub manual_handoff: bool,
    /// The page a person uploads a handoff at.
    pub upload_page_url: &'static str,
    /// One sentence on the access gate, so a caller knows this is not a
    /// self-serve API.
    pub note: &'static str,
}

/// The declaration for this provider.
#[must_use]
pub fn declaration() -> CapabilityDeclaration {
    CapabilityDeclaration {
        platform: limits::PLATFORM,
        display_name: "Rumble",
        video_source: MediaRequirement::LocalFileOnly,
        max_title_chars: limits::TITLE_MAX_CHARS,
        max_caption_chars: limits::max_caption_chars(),
        max_video_duration_seconds: limits::max_duration_seconds().map(u64::from),
        max_video_bytes: limits::max_bytes(),
        handoff_access_class: AccessClass::ManualHandoff,
        partner_access_class: AccessClass::RestrictedApi,
        integration: INTEGRATION_UNCERTAIN,
        verified_live: LIVE_VERIFIED,
        manual_handoff: true,
        upload_page_url: DEFAULT_UPLOAD_PAGE_URL,
        note: "Rumble's upload API is partner-gated: a key is issued to partners and there is no \
               self-serve developer console comparable to Meta's or Google's. Without a key xPST \
               exports the rendition and a caption file for a manual upload (the reliable path); \
               with accounts.rumble.api_key set it POSTs to the partner endpoint. Not advertised \
               as ready until one live upload succeeds.",
    }
}

/// The provider manifest, as data.
///
/// Mirrors `RumbleUploader.manifest` in `src/xpst/platforms/rumble.py`: the
/// same name, roles, capabilities, auth mode, notes and `extra` fields, so a
/// surface that renders the Python manifest renders the same document here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub name: &'static str,
    pub display_name: &'static str,
    pub roles: &'static [&'static str],
    pub capabilities: &'static [&'static str],
    /// `unknown` when no key is configured, `api_v2` when one is.
    pub auth_mode: &'static str,
    pub is_official_api: bool,
    pub docs_url: &'static str,
    pub notes: &'static str,
    pub content: &'static [&'static str],
    pub integration: &'static str,
    pub verified_live: bool,
    pub mode: crate::publish::Mode,
    pub manual_handoff: bool,
    pub upload_page_url: String,
}

/// The manifest for this provider, for the configured path.
#[must_use]
pub fn manifest(config: &crate::publish::RumbleConfig) -> Manifest {
    Manifest {
        name: limits::PLATFORM,
        display_name: "Rumble",
        roles: &["video_destination"],
        capabilities: &["upload", "health"],
        auth_mode: match config.mode() {
            crate::publish::Mode::Api => "api_v2",
            crate::publish::Mode::ManualHandoff => "unknown",
        },
        is_official_api: true,
        docs_url: "https://rumble.com/",
        notes:
            "Long-form video. Upload API is partner-gated with no self-serve developer console: \
                xPST publishes through it when an API key is configured, and otherwise exports the \
                rendition for a manual handoff. Not advertised as ready until one live upload \
                succeeds.",
        content: &["video"],
        integration: INTEGRATION_UNCERTAIN,
        verified_live: LIVE_VERIFIED,
        mode: config.mode(),
        manual_handoff: true,
        upload_page_url: config.upload_page_url.clone(),
    }
}

/// The canonical capability document for the engine's provider boundary.
///
/// `AccessClass::ManualHandoff` is class D in
/// `docs/PLATFORM-CAPABILITY-MATRIX.md` §2: the path that ships without a key.
/// `supports_readback` and `supports_delete` are both false: the partner API
/// exposes neither a readback nor a delete in the contract xPST relies on, and
/// the Python uploader's `delete` reports `PENDING` (a manual action in Rumble
/// Studio) rather than pretending.
///
/// `max_caption_chars` is `usize::MAX` because the contract's field is not
/// optional and Rumble declares no caption ceiling
/// (`xpst_core::content::text_limit("rumble")` is `None`); a caller comparing a
/// caption length against it therefore never refuses on length, which is the
/// honest behaviour. [`declaration`] carries the `Option` for a surface that
/// wants to say "no declared limit".
///
/// Only the `Video` modality is declared: the Python manifest's
/// `content: ("video",)` and the content contract's `declared: &[Video]` are
/// the contract.
#[must_use]
pub fn provider_capabilities() -> ProviderCapabilities {
    let declaration = declaration();
    ProviderCapabilities {
        platform: PlatformId::Rumble,
        display_name: declaration.display_name.to_owned(),
        access_class: AccessClass::ManualHandoff,
        max_caption_chars: declaration.max_caption_chars.unwrap_or(usize::MAX),
        modalities: vec![ModalityCapability {
            kind: ContentKind::Video,
            transport: MediaTransportRule::LocalFileOnly,
            max_items: 1,
            max_bytes: declaration.max_video_bytes,
            max_duration_seconds: declaration.max_video_duration_seconds,
        }],
        supported_visibilities: vec![Visibility::Public],
        supports_readback: false,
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
    fn the_declaration_reports_no_invented_ceiling() {
        let declaration = declaration();
        assert_eq!(declaration.max_title_chars, 100);
        assert_eq!(declaration.max_caption_chars, None);
        assert_eq!(declaration.max_video_duration_seconds, None);
        assert_eq!(declaration.max_video_bytes, None);
    }

    #[test]
    fn the_declaration_states_both_access_classes_and_the_uncertainty() {
        let declaration = declaration();
        assert_eq!(declaration.handoff_access_class, AccessClass::ManualHandoff);
        assert_eq!(declaration.partner_access_class, AccessClass::RestrictedApi);
        assert_eq!(declaration.integration, "integration_uncertain");
        assert!(!declaration.verified_live);
        assert!(declaration.manual_handoff);
        assert_eq!(declaration.upload_page_url, "https://rumble.com/upload.php");
        assert!(declaration.note.contains("partner-gated"));
        assert!(declaration.note.contains("no self-serve developer console"));
        assert!(declaration.note.contains("accounts.rumble.api_key"));
    }

    #[test]
    fn the_canonical_capability_document_matches_the_contract() {
        let capabilities = provider_capabilities();
        assert_eq!(capabilities.platform, PlatformId::Rumble);
        assert_eq!(capabilities.access_class, AccessClass::ManualHandoff);
        assert_eq!(capabilities.max_caption_chars, usize::MAX);
        assert!(!capabilities.supports_readback);
        assert!(!capabilities.supports_delete);
        assert!(capabilities.gate_note.contains("partner-gated"));
        assert!(capabilities
            .gate_note
            .contains("no self-serve developer console"));
        assert!(capabilities.supports(ContentKind::Video));
        // The content contract declares video only; do not over-claim.
        assert!(!capabilities.supports(ContentKind::Image));
        assert!(!capabilities.supports(ContentKind::Text));
        assert!(!capabilities.supports(ContentKind::Carousel));
        assert!(capabilities.supports_visibility(Visibility::Public));
        assert!(!capabilities.supports_visibility(Visibility::Private));
        assert!(!capabilities.supports_visibility(Visibility::Unlisted));

        let video = capabilities
            .modality(ContentKind::Video)
            .expect("video modality");
        assert_eq!(video.transport, MediaTransportRule::LocalFileOnly);
        assert_eq!(video.max_items, 1);
        assert_eq!(video.max_bytes, None);
        assert_eq!(video.max_duration_seconds, None);
    }
}
