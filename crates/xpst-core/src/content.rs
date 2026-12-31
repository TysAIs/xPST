//! Canonical publish vocabulary, ported from `src/xpst/content.py`.
//!
//! The Python module is the source of truth for what xPST can publish and to
//! which destination; this is a behaviour-for-behaviour port of the parts the
//! Rust engine needs first (content types, per-destination capability rows).
//! Every value here was asserted against a fixture captured by running the
//! Python functions (`crates/xpst-core/tests/content_parity.rs`, removed with the
//! parity harness in M0.2). The table is frozen with the Python tree from here
//! on, so a change on either side is a hand review, not a red test.
//!
//! Nothing in this module performs I/O: the capability questions are answered
//! before any network call, which is the whole point of the contract.

use std::fmt;

use crate::envelope::{self, VideoEnvelope};

/// The content types xPST can reason about.
///
/// `Thread` is a distinct type rather than an alias for `Text` because X
/// declares it by name: a text-only thread has no implementation, and saying so
/// explicitly is the point of the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContentType {
    Video,
    Image,
    Carousel,
    Text,
    Thread,
}

/// Canonical order used by the capability matrix, tests and surfaces.
pub const CONTENT_TYPES: [ContentType; 5] = [
    ContentType::Video,
    ContentType::Image,
    ContentType::Carousel,
    ContentType::Text,
    ContentType::Thread,
];

impl ContentType {
    /// The canonical spelling. It is the only one xPST ever emits.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Image => "image",
            Self::Carousel => "carousel",
            Self::Text => "text",
            Self::Thread => "thread",
        }
    }

    /// Human-facing noun used in messages: `"text posts"`.
    #[must_use]
    pub fn label(self) -> String {
        format!("{} posts", self.as_str())
    }
}

impl fmt::Display for ContentType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Accepted spellings mapped onto the canonical vocabulary. Aliases exist so a
/// caller saying "reel" or "photo" is understood rather than rejected; the
/// canonical `as_str` value is the only spelling xPST ever emits.
const CONTENT_TYPE_ALIASES: [(&str, ContentType); 20] = [
    ("video", ContentType::Video),
    ("videos", ContentType::Video),
    ("short", ContentType::Video),
    ("shorts", ContentType::Video),
    ("reel", ContentType::Video),
    ("reels", ContentType::Video),
    ("image", ContentType::Image),
    ("images", ContentType::Image),
    ("photo", ContentType::Image),
    ("photos", ContentType::Image),
    ("picture", ContentType::Image),
    ("carousel", ContentType::Carousel),
    ("album", ContentType::Carousel),
    ("gallery", ContentType::Carousel),
    ("text", ContentType::Text),
    ("status", ContentType::Text),
    ("post", ContentType::Text),
    ("tweet", ContentType::Text),
    ("thread", ContentType::Thread),
    ("threads", ContentType::Thread),
];

/// Base-class equivalent of the Python `ContentContractError`: an input that is
/// not part of the vocabulary is refused by name, never guessed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentContractError {
    /// The content-type spelling is not in the vocabulary.
    UnknownContentType(String),
    /// The video-mode spelling is not `shorts` or `long`.
    UnknownVideoMode(String),
    /// A per-destination override is neither an object nor a bare string.
    OverrideNotAnObject(String),
}

impl fmt::Display for ContentContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownContentType(value) => {
                let known = CONTENT_TYPES
                    .iter()
                    .map(|item| item.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    formatter,
                    "Unknown content type '{value}': choose one of {known}."
                )
            }
            Self::UnknownVideoMode(value) => write!(
                formatter,
                "Unknown video mode '{value}': choose one of shorts, long."
            ),
            Self::OverrideNotAnObject(kind) => write!(
                formatter,
                "per-destination override must be an object, got {kind}"
            ),
        }
    }
}

impl std::error::Error for ContentContractError {}

/// Return the canonical [`ContentType`] for a caller-supplied value.
///
/// Dash and space spellings are understood (`"image-carousel"`), matching the
/// Python `coerce_content_type` key normalisation exactly.
pub fn coerce_content_type(value: &str) -> Result<ContentType, ContentContractError> {
    let key = value.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    CONTENT_TYPE_ALIASES
        .iter()
        .find(|(label, _)| *label == key)
        .map(|(_, content_type)| *content_type)
        .ok_or_else(|| ContentContractError::UnknownContentType(value.to_owned()))
}

/// How a destination can receive the bytes of a media file.
///
/// This is the second half of a capability question: a destination can support
/// a content type and still be unable to take the file xPST has, because it
/// fetches the media itself instead of accepting an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaTransport {
    /// xPST sends the bytes (multipart, resumable, chunked).
    LocalUpload,
    /// The destination retrieves the media from a public URL, which a local
    /// tool cannot provide: no local file can ever be published there.
    PublicUrl,
}

impl MediaTransport {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalUpload => "local_upload",
            Self::PublicUrl => "public_url",
        }
    }
}

/// Stable code for "this destination cannot take the local file you gave it".
pub const MEDIA_TRANSPORT_ERROR_CODE: &str = "content_type.media_transport";

/// The exact requirement for a destination that fetches media itself.
///
/// Copied verbatim from `xpst.content.THREADS_PUBLIC_URL_REQUIREMENT`, which is
/// grounded in Meta's Threads API docs: the container takes a `video_url`, so
/// the media must already be on a public server. It is quoted in refusal
/// messages instead of paraphrased — a user acting on the refusal needs the
/// platform's own constraint, not xPST's summary of it.
pub const THREADS_PUBLIC_URL_REQUIREMENT: &str = "Threads has no upload endpoint: its API fetches your media from a public server, and xPST is a local tool with no server to host a file for it. A local file cannot be published to Threads, and xPST cannot deliver a media URL either yet — post this content from the Threads app instead.";

/// The requirement for an Instagram **feed image** (`C-12`).
///
/// Instagram is the destination whose answer differs by modality: a Reel takes a
/// local file over Meta's resumable upload, and a feed image does not — Meta
/// fetches the picture from a public HTTPS URL itself. A single per-destination
/// flag cannot say that, which is why [`media_transport_for`] exists.
pub const INSTAGRAM_IMAGE_PUBLIC_URL_REQUIREMENT: &str = "Instagram fetches feed images from a public HTTPS URL itself — there is no way to send it an image file, so a local image would be refused after the upload started. Put the image at a public URL (any host, or a CDN) and post that URL, or publish the photo from the Instagram app. (A Reel is different: a local video is uploaded over Meta's resumable endpoint.)";

/// The stable code the Instagram adapter refuses a local feed image with
/// (`crates/xpst-provider-instagram/src/capability.rs`). The preview reports
/// the same code so a client can branch on one spelling before the tap.
pub const INSTAGRAM_IMAGE_NEEDS_PUBLIC_URL_CODE: &str = "instagram.image.needs_public_url";

/// How a destination accepts media for one modality.
///
/// The same vocabulary as `xpst_provider::contract::MediaTransportRule`, kept
/// here because `xpst-core` is the base crate and must not depend on
/// `xpst-provider`. The two are converted at the boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// How a destination accepts media for one modality (`C-12`).
///
/// `content_type` is the post's kind and `item_kind` is one item's kind, because
/// a carousel's children each follow their own rule: an Instagram carousel takes
/// a local **video** child and refuses a local **image** child.
///
/// The table is deliberately explicit rather than derived from
/// [`DESTINATION_CONTENT_PROFILES`]'s single `media_transport` scalar, which
/// cannot express "video yes, image no".
#[must_use]
pub fn media_transport_for(
    platform: &str,
    content_type: Option<ContentType>,
    item_kind: Option<MediaKind>,
) -> MediaTransportRule {
    let platform = platform.trim().to_ascii_lowercase();
    match (platform.as_str(), content_type, item_kind) {
        // A text post carries no media.
        (_, Some(ContentType::Text | ContentType::Thread), _) => MediaTransportRule::None,
        // Threads fetches everything itself.
        ("threads", _, _) => MediaTransportRule::PublicUrlOnly,
        // Instagram: a feed image is URL-only whatever the post claims to be
        // (Meta fetches feed photos from a public URL and cannot take an image
        // file); a Reel and a video child are either; an image child is
        // URL-only.
        ("instagram", _, Some(MediaKind::Image)) => MediaTransportRule::PublicUrlOnly,
        ("instagram", Some(ContentType::Image), _) => MediaTransportRule::PublicUrlOnly,
        ("instagram", Some(ContentType::Carousel), _) => MediaTransportRule::LocalFileOrPublicUrl,
        ("instagram", Some(ContentType::Video), _) => MediaTransportRule::LocalFileOrPublicUrl,
        ("instagram", _, Some(MediaKind::Video)) => MediaTransportRule::LocalFileOrPublicUrl,
        // Everything else uploads the bytes itself.
        _ => MediaTransportRule::LocalFileOnly,
    }
}

/// Maximum number of media items one post may carry (`MAX_MEDIA_ITEMS`).
pub const MAX_MEDIA_ITEMS: usize = 10;

/// File suffixes xPST treats as video (classification is by extension only —
/// no ffprobe, no I/O — so it is safe in a side-effect-free preflight).
pub const VIDEO_EXTENSIONS: [&str; 8] = [
    ".mp4", ".mov", ".avi", ".mkv", ".webm", ".flv", ".wmv", ".m4v",
];

/// File suffixes xPST treats as still images.
pub const IMAGE_EXTENSIONS: [&str; 7] = [".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp", ".tiff"];

/// What kind of media a path carries, as far as the contract can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Image,
    /// Neither a known video nor a known image suffix: the caller's content
    /// type decides what to attempt, never an invented guess.
    Unknown,
}

impl MediaKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Image => "image",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for MediaKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Classify one media path as video, image or unknown, by extension.
///
/// Mirrors `xpst.content.media_kind`: only the final dotted suffix counts, and
/// hidden-file names without a second dot have no suffix.
#[must_use]
pub fn media_kind(path: &str) -> MediaKind {
    let suffix = file_suffix(path);
    if VIDEO_EXTENSIONS.contains(&suffix.as_str()) {
        MediaKind::Video
    } else if IMAGE_EXTENSIONS.contains(&suffix.as_str()) {
        MediaKind::Image
    } else {
        MediaKind::Unknown
    }
}

/// Lowercase dotted suffix of a path, or `""` — `pathlib.Path(...).suffix`.
#[must_use]
pub fn file_suffix(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rfind('.') {
        // `.bashrc` is a name, not an extension.
        Some(0) | None => String::new(),
        Some(index) => name[index..].to_ascii_lowercase(),
    }
}

/// Maximum characters one post's text may carry, per destination.
///
/// This is THE single source for the limit: the uploaders import it, each
/// provider manifest reports it, and a refusal quotes it. A destination absent
/// from this table has no verified limit, so nothing is checked for it — xPST
/// does not invent a character count it has not confirmed.
pub const TEXT_LIMITS: [(&str, usize); 6] = [
    ("x", 280),
    ("threads", 500),
    ("instagram", 2200),
    ("tiktok", 2200),
    ("messenger", 640),
    ("bluesky", 300),
];

/// The verified maximum text length for a destination, or `None`.
#[must_use]
pub fn text_limit(platform: &str) -> Option<usize> {
    let key = platform.trim().to_ascii_lowercase();
    TEXT_LIMITS
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, limit)| *limit)
}

/// One destination's content capabilities: what it claims versus what the
/// engine can really do.
#[derive(Debug, Clone, Copy)]
pub struct DestinationContentProfile {
    pub platform: &'static str,
    pub display_name: &'static str,
    /// `false` for a messaging-only destination (Messenger), which is never a
    /// publishing target.
    pub publishing: bool,
    pub media_transport: MediaTransport,
    /// Labels the provider manifest declares (may be false claims).
    pub declared: &'static [ContentType],
    /// Content types **this workspace** has real publishing code for.
    ///
    /// Validation uses this set, never `declared`. It is empty for a
    /// destination that is declared but has no provider crate here (TikTok,
    /// Threads, Facebook, Rumble, Messenger): the planner refuses those with
    /// [`crate::plan::UNIMPLEMENTED_DESTINATION_CODE`] instead of accepting a
    /// destination nothing can publish to. [`provider_crate`] is the
    /// machine-checkable half of the same claim, and
    /// `tests/capability_truth.rs` fails if the two ever disagree.
    pub implemented: &'static [ContentType],
    /// Content types the **shipped Python engine** implements.
    ///
    /// A different question from `implemented`, and both are honest: this one
    /// describes the destination's capability as the product ships it, while
    /// `implemented` describes what this workspace can execute today. `preflight`
    /// is a *plan*, not an execution — it must answer what the shipped engine
    /// would do, so it reads this set (a plan that refused TikTok because this
    /// workspace has no TikTok provider crate would be a plan the product does
    /// not have). Pinned row by row against
    /// `tests/fixtures/preflight_tables.json`, captured from
    /// `xpst.content.DESTINATION_CONTENT_PROFILES`.
    pub python_implemented: &'static [ContentType],
}

impl DestinationContentProfile {
    /// Whether the engine has a real implementation for this content type.
    #[must_use]
    pub fn supports(&self, content_type: ContentType) -> bool {
        self.implemented.contains(&content_type)
    }

    /// Whether this destination declares the type in its manifest.
    #[must_use]
    pub fn declares(&self, content_type: ContentType) -> bool {
        self.declared.contains(&content_type)
    }

    /// False declarations: claimed in the manifest, no code behind them.
    #[must_use]
    pub fn declared_but_unimplemented(&self) -> Vec<ContentType> {
        self.declared
            .iter()
            .copied()
            .filter(|item| !self.implemented.contains(item))
            .collect()
    }

    /// Whether a local file can reach this destination at all.
    #[must_use]
    pub fn accepts_local_media(&self) -> bool {
        self.media_transport == MediaTransport::LocalUpload
    }

    /// The declared video envelope for this destination, if it publishes video.
    #[must_use]
    pub fn video_envelope(&self) -> Option<&'static VideoEnvelope> {
        envelope::video_envelope(self.platform)
    }
}

/// The destinations a post may target, in the order every surface lists them.
///
/// Mirrors `xpst.content.PUBLISH_DESTINATIONS`. The order is load-bearing: the
/// format route, the plan's destination list and the "connected:" sentence all
/// read it, so a plan reads the same way on every surface.
pub const PUBLISH_DESTINATIONS: [&str; 8] = [
    "youtube",
    "x",
    "instagram",
    "tiktok",
    "threads",
    "facebook",
    "rumble",
    "bluesky",
];

/// THE capability table, mirroring `DESTINATION_CONTENT_PROFILES`.
///
/// `declared` is what the platform's own manifest claims and matches Python's
/// table exactly. `implemented` is the honest half: it lists only the content
/// types a crate **in this workspace** can actually publish. TikTok, Threads,
/// Facebook, Rumble and Messenger are declared-but-unimplemented here — Python
/// has adapters for them, this engine has none — so they carry `&[]` and the
/// planner refuses them rather than accepting a destination nothing can publish
/// to.
pub static DESTINATION_CONTENT_PROFILES: [DestinationContentProfile; 9] = [
    DestinationContentProfile {
        platform: "youtube",
        display_name: "YouTube",
        publishing: true,
        media_transport: MediaTransport::LocalUpload,
        declared: &[ContentType::Video],
        implemented: &[ContentType::Video],
        python_implemented: &[ContentType::Video],
    },
    DestinationContentProfile {
        platform: "x",
        display_name: "X",
        publishing: true,
        media_transport: MediaTransport::LocalUpload,
        declared: &[
            ContentType::Video,
            ContentType::Carousel,
            ContentType::Text,
            ContentType::Image,
        ],
        implemented: &[
            ContentType::Video,
            ContentType::Carousel,
            ContentType::Text,
            ContentType::Image,
        ],
        python_implemented: &[
            ContentType::Video,
            ContentType::Carousel,
            ContentType::Text,
            ContentType::Image,
        ],
    },
    DestinationContentProfile {
        platform: "instagram",
        display_name: "Instagram Reels",
        publishing: true,
        media_transport: MediaTransport::LocalUpload,
        declared: &[
            ContentType::Video,
            ContentType::Image,
            ContentType::Carousel,
        ],
        implemented: &[
            ContentType::Video,
            ContentType::Carousel,
            ContentType::Image,
        ],
        python_implemented: &[
            ContentType::Video,
            ContentType::Carousel,
            ContentType::Image,
        ],
    },
    DestinationContentProfile {
        platform: "tiktok",
        display_name: "TikTok",
        publishing: true,
        media_transport: MediaTransport::LocalUpload,
        declared: &[ContentType::Video],
        implemented: &[],
        python_implemented: &[ContentType::Video],
    },
    DestinationContentProfile {
        platform: "threads",
        display_name: "Threads",
        publishing: true,
        media_transport: MediaTransport::PublicUrl,
        declared: &[ContentType::Video, ContentType::Text],
        implemented: &[],
        python_implemented: &[ContentType::Video, ContentType::Text],
    },
    DestinationContentProfile {
        platform: "facebook",
        display_name: "Facebook Page",
        publishing: true,
        media_transport: MediaTransport::LocalUpload,
        declared: &[ContentType::Video],
        implemented: &[],
        python_implemented: &[ContentType::Video],
    },
    DestinationContentProfile {
        platform: "rumble",
        display_name: "Rumble",
        publishing: true,
        media_transport: MediaTransport::LocalUpload,
        declared: &[ContentType::Video],
        implemented: &[],
        python_implemented: &[ContentType::Video],
    },
    DestinationContentProfile {
        platform: "bluesky",
        display_name: "Bluesky",
        publishing: true,
        media_transport: MediaTransport::LocalUpload,
        declared: &[ContentType::Text, ContentType::Image, ContentType::Carousel],
        implemented: &[ContentType::Text, ContentType::Image, ContentType::Carousel],
        python_implemented: &[ContentType::Text, ContentType::Image, ContentType::Carousel],
    },
    DestinationContentProfile {
        platform: "messenger",
        display_name: "Messenger",
        publishing: false,
        media_transport: MediaTransport::LocalUpload,
        declared: &[ContentType::Text],
        implemented: &[],
        python_implemented: &[ContentType::Text],
    },
];

/// The workspace crate that publishes to a destination, when one exists.
///
/// This is the machine-checkable form of "implemented": a destination is only
/// implemented if a crate in this workspace carries a real publish path for it.
/// `None` is a truthful answer, not an error — the destination is declared and
/// this engine cannot publish to it yet.
pub const DESTINATION_PROVIDER_CRATES: [(&str, Option<&str>); 9] = [
    ("youtube", Some("xpst-provider-youtube")),
    ("x", Some("xpst-provider-x")),
    ("instagram", Some("xpst-provider-instagram")),
    // No Rust provider exists for these. Python does; this engine does not, and
    // saying so is the point of the table.
    ("tiktok", None),
    ("threads", None),
    ("facebook", None),
    ("rumble", None),
    ("bluesky", Some("xpst-provider-bluesky")),
    ("messenger", None),
];

/// The provider crate for a destination, or `None` when nothing here publishes
/// to it.
#[must_use]
pub fn provider_crate(platform: &str) -> Option<&'static str> {
    let key = platform.trim().to_ascii_lowercase();
    DESTINATION_PROVIDER_CRATES
        .iter()
        .find(|(name, _)| *name == key)
        .and_then(|(_, krate)| *krate)
}

/// Return the capability profile for a destination, or `None` if unknown.
///
/// An unknown destination is *not* assumed capable.
#[must_use]
pub fn content_profile(platform: &str) -> Option<&'static DestinationContentProfile> {
    let key = platform.trim().to_ascii_lowercase();
    DESTINATION_CONTENT_PROFILES
        .iter()
        .find(|profile| profile.platform == key)
}

/// Content types the destination's manifest declares (may be false).
#[must_use]
pub fn declared_content_types(platform: &str) -> Vec<ContentType> {
    content_profile(platform).map_or_else(Vec::new, |profile| profile.declared.to_vec())
}

/// Content types the destination can actually publish today.
#[must_use]
pub fn implemented_content_types(platform: &str) -> Vec<ContentType> {
    content_profile(platform).map_or_else(Vec::new, |profile| profile.implemented.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_instagram_image_item_is_public_url_only_whatever_the_post_claims_to_be() {
        for content_type in [
            None,
            Some(ContentType::Image),
            Some(ContentType::Carousel),
            Some(ContentType::Video),
        ] {
            assert_eq!(
                media_transport_for("instagram", content_type, Some(MediaKind::Image)),
                MediaTransportRule::PublicUrlOnly,
                "instagram image item with content_type {content_type:?}"
            );
        }
    }

    #[test]
    fn an_instagram_video_item_is_local_file_or_public_url() {
        for content_type in [None, Some(ContentType::Video), Some(ContentType::Carousel)] {
            assert_eq!(
                media_transport_for("instagram", content_type, Some(MediaKind::Video)),
                MediaTransportRule::LocalFileOrPublicUrl,
                "instagram video item with content_type {content_type:?}"
            );
        }
    }

    #[test]
    fn an_instagram_carousel_child_follows_its_own_kind() {
        assert_eq!(
            media_transport_for(
                "instagram",
                Some(ContentType::Carousel),
                Some(MediaKind::Image)
            ),
            MediaTransportRule::PublicUrlOnly
        );
        assert_eq!(
            media_transport_for(
                "instagram",
                Some(ContentType::Carousel),
                Some(MediaKind::Video)
            ),
            MediaTransportRule::LocalFileOrPublicUrl
        );
    }

    #[test]
    fn threads_is_public_url_only_and_other_destinations_upload_locally() {
        assert_eq!(
            media_transport_for("threads", Some(ContentType::Video), Some(MediaKind::Video)),
            MediaTransportRule::PublicUrlOnly
        );
        assert_eq!(
            media_transport_for("youtube", Some(ContentType::Video), Some(MediaKind::Video)),
            MediaTransportRule::LocalFileOnly
        );
        assert_eq!(
            media_transport_for("x", Some(ContentType::Image), Some(MediaKind::Image)),
            MediaTransportRule::LocalFileOnly
        );
        assert_eq!(
            media_transport_for("instagram", Some(ContentType::Text), None),
            MediaTransportRule::None
        );
    }
}
