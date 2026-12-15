//! Instagram's documented limits, enforced conservatively.
//!
//! Three of these numbers are published inconsistently by Meta. Each one is
//! resolved *downwards* and the reason is recorded next to the constant, because
//! a limit that changes without its justification is a limit nobody can review.
//!
//! # What the first version got wrong (`H-10`, `M-03`)
//!
//! * **Caption length is counted in UTF-16 code units, not `char`s.** Meta's
//!   own counter is a JavaScript string length, so an emoji outside the BMP
//!   costs two. Counting `char`s let a caption of 1,200 emoji through as "1,200
//!   characters" when Meta saw 2,400 and refused it after the container was
//!   created.
//! * **`#` and `@` are tokens, not characters.** `user@example.com`,
//!   `https://site.com/#anchor` and `C#12` are not mentions or hashtags, and
//!   counting them refused captions that were inside the limit. URL tokens are
//!   stripped before counting, because a URL's fragment is the common shape.
//! * **A Reel and a carousel video child have different envelopes.** A Reel may
//!   be 900 s and 1 GiB; a carousel child may be 60 s and 100 MiB. One shared
//!   envelope let a 5-minute carousel child through to a late rejection.
//! * **`NaN` passes every `>` comparison.** `duration > cap` is `false` for
//!   `NaN`, so a broken probe sailed through every check. A non-finite or
//!   non-positive duration is a *measured-and-impossible* value and is refused.
//! * **A public URL was never validated.** Meta fetches it, so a `localhost` or
//!   RFC 1918 address is a request Meta cannot complete — and an SSRF probe into
//!   the operator's own network.

use std::path::Path;

use xpst_core::content::text_limit;
use xpst_core::envelope::video_envelope;
use xpst_core::ingest::ingest_spec;
use xpst_provider::url::validate_public_media_url;

use crate::error::Refusal;
use crate::media::{MediaMeasurements, MediaSource};

/// The platform key used by the shared capability table.
pub const PLATFORM: &str = "instagram";

/// Caption ceiling, in UTF-16 code units.
///
/// Read from the shared table (`xpst_core::content::text_limit`) rather than
/// restated, so the preflight, the capability document and this enforcement
/// cannot drift apart. The fallback exists only so this function is total.
#[must_use]
pub fn max_caption_chars() -> usize {
    text_limit(PLATFORM).unwrap_or(2200)
}

/// Hashtags per caption.
///
/// The IG User Media reference states it directly: "Maximum 2200 characters,
/// 30 hashtags, and 20 @ tags".
pub const MAX_HASHTAGS: usize = 30;

/// `@` mentions per caption, from the same sentence as [`MAX_HASHTAGS`].
pub const MAX_MENTIONS: usize = 20;

/// Carousel children — **10, not 20**.
///
/// Meta's Content Publishing guide says "up to 20 images, videos, or a
/// combination of the two" twice in its carousel section, and then says
/// "Carousels are limited to 20". The IG User Media reference's `children` row
/// says "An array of up to 10 container IDs … Carousels can have up to 10 total
/// images, videos, or a mix of the two". Two endpoints, two answers, same day.
///
/// We take 10. A carousel that is refused locally costs one edit; a carousel
/// sent to a platform whose own reference says 10 risks the platform dropping
/// items — and a silently shortened carousel is a published post that no longer
/// says what its author wrote.
pub const MAX_CAROUSEL_CHILDREN: usize = 10;

/// A carousel is at least two items; one item is an image or a Reel.
pub const MIN_CAROUSEL_CHILDREN: usize = 2;

/// API-published posts per 24 hours — **50, not 100**.
///
/// The Content Publishing guide's "Rate Limit" section says 100 API-published
/// posts per 24 hours (carousels counting as one). Its carousel section says
/// "Accounts are limited to 50 published posts within a 24-hour period", and the
/// `content_publishing_limit` reference documents `config.quota_total` as
/// "currently 50" with a 86,400-second window.
///
/// We take 50 because that is the number the platform's *own counter* reports:
/// publishing at 51 would be refused by Meta anyway, after the container was
/// created and the video uploaded. Stopping at the lower documented figure turns
/// a late, expensive failure into a refusal before upload. Being wrong in this
/// direction costs one post; being wrong in the other costs a wasted upload and
/// an intermittent error nobody can reproduce.
pub const MAX_POSTS_PER_DAY: u32 = 50;

/// Shortest Reel Meta will transcode.
///
/// Meta's Reels specification says 3 s minimum. A 0.4 s clip is a measured,
/// valid file that the platform rejects after the upload, so it is refused
/// locally.
pub const REEL_MIN_DURATION_SECONDS: f64 = 3.0;

/// Longest Reel, from the shared envelope (15 minutes).
pub const REEL_MAX_DURATION_SECONDS: u64 = 900;

/// Largest Reel — **1 GiB, not 4 GiB** (`M-03`).
///
/// Meta's Reels API reference caps a Reel at 1 GB. The shared envelope carried
/// 4 GB, which is the *upload session* ceiling rather than the Reels ceiling, so
/// a 2 GB file was accepted locally and rejected by `rupload` after the bytes
/// were spent.
pub const REEL_MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// Shortest carousel video child.
pub const CAROUSEL_VIDEO_MIN_DURATION_SECONDS: f64 = 3.0;

/// Longest carousel video child — **60 s**, not the Reel ceiling.
pub const CAROUSEL_VIDEO_MAX_DURATION_SECONDS: u64 = 60;

/// Largest carousel video child — **100 MiB**, not the Reel ceiling.
pub const CAROUSEL_VIDEO_MAX_BYTES: u64 = 100 * 1024 * 1024;

/// Which envelope a video is being measured against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoKind {
    /// A Reel: the post itself.
    Reel,
    /// A video child of a carousel.
    CarouselChild,
}

impl VideoKind {
    /// The shortest duration this kind accepts.
    #[must_use]
    pub const fn min_duration_seconds(self) -> f64 {
        match self {
            Self::Reel => REEL_MIN_DURATION_SECONDS,
            Self::CarouselChild => CAROUSEL_VIDEO_MIN_DURATION_SECONDS,
        }
    }

    /// The longest duration this kind accepts.
    #[must_use]
    pub const fn max_duration_seconds(self) -> u64 {
        match self {
            Self::Reel => REEL_MAX_DURATION_SECONDS,
            Self::CarouselChild => CAROUSEL_VIDEO_MAX_DURATION_SECONDS,
        }
    }

    /// The largest file this kind accepts.
    #[must_use]
    pub const fn max_bytes(self) -> u64 {
        match self {
            Self::Reel => REEL_MAX_BYTES,
            Self::CarouselChild => CAROUSEL_VIDEO_MAX_BYTES,
        }
    }

    /// The word a refusal uses for this kind.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Reel => "Reel",
            Self::CarouselChild => "carousel video",
        }
    }
}

/// The caption length Meta counts: UTF-16 code units.
///
/// A JavaScript `String.length` is UTF-16, so an astral character (an emoji, a
/// CJK extension-B ideograph) costs two. Counting `char`s under-reported every
/// caption containing one.
#[must_use]
pub fn caption_length(caption: &str) -> usize {
    caption.encode_utf16().count()
}

/// Whether a caption is longer than Instagram accepts.
#[must_use]
pub fn caption_violation(caption: &str) -> Option<Refusal> {
    let length = caption_length(caption);
    let limit = max_caption_chars();
    if length <= limit {
        return None;
    }
    let scalars = caption.chars().count();
    let note = if scalars == length {
        String::new()
    } else {
        format!(
            " (that is {scalars} characters, but Instagram counts UTF-16 code units, so an \
             emoji or other astral character costs two)"
        )
    };
    Some(Refusal::new(
        "instagram.caption.too_long",
        format!(
            "The caption is {length} UTF-16 code units; Instagram accepts {limit}{note}. \
             Shorten it — xPST will not silently truncate a caption."
        ),
    ))
}

/// Number of hashtag tokens in a caption.
///
/// A token is a `#` at the start of the string or after a non-word character,
/// followed by at least one word character. `https://site.com/#anchor` is a URL
/// fragment, not a hashtag, so URL tokens are removed first. `C#12` is a
/// language name, not a tag, so a `#` preceded by a word character does not
/// count.
///
/// Counts every token without de-duplicating: Instagram's ceiling is about how
/// many tags the caption carries, and a caption that spells the same tag twice
/// still carries it twice. Over-counting refuses early, which is the safe
/// direction.
#[must_use]
pub fn hashtag_count(caption: &str) -> usize {
    count_tokens(&strip_urls(caption), '#')
}

/// Number of `@` mention tokens in a caption, counted like [`hashtag_count`].
///
/// `user@example.com` is an email address, not a mention, so a `@` preceded by a
/// word character does not count.
#[must_use]
pub fn mention_count(caption: &str) -> usize {
    count_tokens(&strip_urls(caption), '@')
}

/// Count `marker` tokens in `text`.
fn count_tokens(text: &str, marker: char) -> usize {
    let mut count = 0;
    let mut previous: Option<char> = None;
    let mut rest = text.chars().peekable();
    while let Some(character) = rest.next() {
        if character == marker {
            let boundary = previous.is_none_or(|previous| !is_word_char(previous));
            let followed = rest
                .peek()
                .is_some_and(|next| is_word_char(*next) && *next != marker);
            if boundary && followed {
                count += 1;
            }
        }
        previous = Some(character);
    }
    count
}

/// Whether a character continues a word (so a marker after it is not a token).
fn is_word_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Remove URL tokens from a caption, so their `#`/`@` do not count.
///
/// A URL is a whitespace-delimited token that starts with a scheme or `www.`.
/// Removing the whole token is deliberate: `https://x.com/@someone` is a link to
/// a profile, not a mention of it.
fn strip_urls(caption: &str) -> String {
    caption
        .split_whitespace()
        .filter(|token| !looks_like_url(token))
        .collect::<Vec<_>>()
        .join(" ")
}

fn looks_like_url(token: &str) -> bool {
    let lowered = token.to_ascii_lowercase();
    lowered.starts_with("http://") || lowered.starts_with("https://") || lowered.starts_with("www.")
}

/// Whether a caption carries too many hashtags.
#[must_use]
pub fn hashtag_violation(caption: &str) -> Option<Refusal> {
    let count = hashtag_count(caption);
    (count > MAX_HASHTAGS).then(|| {
        Refusal::new(
            "instagram.hashtag.too_many",
            format!(
                "The caption has {count} hashtags; Instagram accepts {MAX_HASHTAGS}. \
                 Remove {}.",
                count - MAX_HASHTAGS
            ),
        )
    })
}

/// Whether a caption carries too many `@` mentions.
#[must_use]
pub fn mention_violation(caption: &str) -> Option<Refusal> {
    let count = mention_count(caption);
    (count > MAX_MENTIONS).then(|| {
        Refusal::new(
            "instagram.mention.too_many",
            format!("The caption has {count} @mentions; Instagram accepts {MAX_MENTIONS}."),
        )
    })
}

/// Whether a carousel has an unusable number of children.
#[must_use]
pub fn carousel_violation(children: usize) -> Option<Refusal> {
    if children > MAX_CAROUSEL_CHILDREN {
        return Some(Refusal::new(
            "instagram.carousel.too_many",
            format!(
                "A carousel can hold at most {MAX_CAROUSEL_CHILDREN} items on Instagram \
                 (got {children}). Split it into two posts — xPST will not drop items silently."
            ),
        ));
    }
    if children < MIN_CAROUSEL_CHILDREN {
        return Some(Refusal::new(
            "instagram.carousel.too_few",
            format!(
                "A carousel needs at least {MIN_CAROUSEL_CHILDREN} items (got {children}). \
                 Post a single image or a Reel instead."
            ),
        ));
    }
    None
}

/// Whether this account has used up the 24-hour publishing allowance.
#[must_use]
pub fn daily_cap_violation(posts_in_last_24h: u32) -> Option<Refusal> {
    (posts_in_last_24h >= MAX_POSTS_PER_DAY).then(|| {
        Refusal::new(
            "instagram.daily_cap.reached",
            format!(
                "This account has already published {posts_in_last_24h} posts in the last 24 \
                 hours and xPST stops at {MAX_POSTS_PER_DAY}. Wait for the window to roll over \
                 — retrying now fails after the upload."
            ),
        )
    })
}

/// Whether a feed image violates Instagram's still-image contract.
///
/// The numbers come from the shared ingest table (`xpst_core::ingest`, itself
/// ported from `src/xpst/media/specs.py`): JPEG/JPEG only, 8 MB, aspect ratio
/// between 4:5 (0.8) and 1.91:1. Meta's media reference additionally mentions
/// PNG in its image specification while the publishing guide's Limitations say
/// "JPEG is the only image format supported"; the narrower reading is the one
/// that refuses early instead of failing after the upload.
#[must_use]
pub fn image_violation(path: Option<&Path>, measurements: &MediaMeasurements) -> Option<Refusal> {
    let spec = ingest_spec(PLATFORM)?;

    if measurements.bytes == Some(0) {
        return Some(Refusal::new(
            "instagram.image.empty",
            "The image file is empty; there is nothing for Instagram to fetch.",
        ));
    }

    if let Some(path) = path {
        if let Some(suffix) = path.extension() {
            let dotted = format!(".{}", suffix.to_string_lossy().to_ascii_lowercase());
            if !spec
                .image_containers
                .iter()
                .any(|allowed| *allowed == dotted)
            {
                return Some(Refusal::new(
                    "instagram.image.unsupported_container",
                    format!(
                        "Instagram feed images must be {}; this one is {dotted}.",
                        spec.image_containers.join(" or ")
                    ),
                ));
            }
        }
    }

    if let (Some(bytes), Some(limit)) = (measurements.bytes, spec.image_max_bytes) {
        if bytes > limit {
            return Some(Refusal::new(
                "instagram.image.too_large",
                format!(
                    "The image is {:.1} MB; Instagram accepts at most {:.1} MB.",
                    bytes as f64 / (1024.0 * 1024.0),
                    limit as f64 / (1024.0 * 1024.0)
                ),
            ));
        }
    }

    if let Some(aspect) = measurements.aspect() {
        let minimum = spec.image_aspect_min.unwrap_or(0.0);
        let maximum = spec.image_aspect_max.unwrap_or(f64::INFINITY);
        // Float comparison with a hair of tolerance: 1080/1350 must not be
        // refused because it landed on 0.7999999999999999.
        if aspect + 1e-9 < minimum || aspect - 1e-9 > maximum {
            return Some(Refusal::new(
                "instagram.image.aspect",
                format!(
                    "The image's aspect ratio is {aspect:.2}:1; Instagram accepts 4:5 (0.80) to \
                     1.91:1. Crop it into that range — Instagram would otherwise reject it or \
                     crop it for you."
                ),
            ));
        }
    }

    None
}

/// Whether a video violates the envelope for its kind.
///
/// The container list still comes from the shared envelope (MP4/MOV, H.264);
/// duration and size come from [`VideoKind`], because a Reel and a carousel
/// child are not the same thing.
#[must_use]
pub fn video_violation(
    path: Option<&Path>,
    measurements: &MediaMeasurements,
    kind: VideoKind,
) -> Option<Refusal> {
    let envelope = video_envelope(PLATFORM)?;

    if measurements.bytes == Some(0) {
        return Some(Refusal::new(
            "instagram.video.empty",
            "The video file is empty; there is nothing to upload.",
        ));
    }

    if let Some(path) = path {
        if let Some(suffix) = path.extension() {
            let dotted = format!(".{}", suffix.to_string_lossy().to_ascii_lowercase());
            if !envelope.containers.iter().any(|allowed| *allowed == dotted) {
                return Some(Refusal::new(
                    "instagram.video.unsupported_container",
                    format!(
                        "Instagram {}s must be {}; this file is {dotted}.",
                        kind.label(),
                        envelope.containers.join(" or ")
                    ),
                ));
            }
        }
    }

    if let Some(seconds) = measurements.duration_seconds {
        // `NaN` passes every `>` comparison, and a broken probe or a division by
        // a zero frame rate produces exactly that. A non-finite or non-positive
        // duration is measured-and-impossible, so it is refused rather than
        // treated as "fits".
        if !seconds.is_finite() || seconds <= 0.0 {
            return Some(Refusal::new(
                "instagram.video.invalid_duration",
                format!(
                    "The {}'s duration measured as {seconds}, which is not a real duration. \
                     Re-probe the file (or re-encode it) before publishing.",
                    kind.label()
                ),
            ));
        }
        if seconds < kind.min_duration_seconds() {
            return Some(Refusal::new(
                "instagram.video.too_short",
                format!(
                    "The {} is {seconds:.1}s; Instagram needs at least {:.0}s.",
                    kind.label(),
                    kind.min_duration_seconds()
                ),
            ));
        }
        if seconds > kind.max_duration_seconds() as f64 {
            return Some(Refusal::new(
                "instagram.video.too_long",
                format!(
                    "The {} is {seconds:.0}s; Instagram {}s stop at {}s.",
                    kind.label(),
                    kind.label(),
                    kind.max_duration_seconds()
                ),
            ));
        }
    }

    if let Some(bytes) = measurements.bytes {
        let limit = kind.max_bytes();
        if bytes > limit {
            return Some(Refusal::new(
                "instagram.video.too_large",
                format!(
                    "The {} is {:.2} GB; Instagram accepts at most {:.2} GB.",
                    kind.label(),
                    bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    limit as f64 / (1024.0 * 1024.0 * 1024.0)
                ),
            ));
        }
    }

    None
}

/// Every caption rule, in the order a user would fix them.
#[must_use]
pub fn caption_check(caption: &str) -> Option<Refusal> {
    caption_violation(caption)
        .or_else(|| hashtag_violation(caption))
        .or_else(|| mention_violation(caption))
}

/// Refusal for a media file with no bytes.
///
/// A zero-byte upload would create a container, send nothing, and then wait for
/// processing that can never finish — a five-minute timeout for a mistake that
/// is visible in a file listing.
#[must_use]
pub fn empty_media_refusal() -> Refusal {
    Refusal::new(
        "instagram.media.empty",
        "That media file is empty, so there is nothing to upload.",
    )
}

/// The media check for one source, by kind.
#[must_use]
pub fn media_check(source: &MediaSource, measurements: &MediaMeasurements) -> Option<Refusal> {
    media_check_for(source, measurements, VideoKind::Reel)
}

/// The media check for one source, against a specific video envelope.
#[must_use]
pub fn media_check_for(
    source: &MediaSource,
    measurements: &MediaMeasurements,
    kind: VideoKind,
) -> Option<Refusal> {
    match source {
        MediaSource::LocalFile(path) => {
            // A local file's size is knowable without the caller, and a size
            // limit that is only enforced when a caller volunteers a number is
            // not enforced. Metadata is cheap and reads no bytes.
            let mut measured = *measurements;
            if measured.bytes.is_none() {
                measured.bytes = std::fs::metadata(path).ok().map(|metadata| metadata.len());
            }
            if is_image_path(path) {
                image_violation(Some(path), &measured)
            } else {
                video_violation(Some(path), &measured, kind)
            }
        }
        // A URL is measured by whoever uploaded it; only the format-free rules
        // can be checked, and the platform's own limits still apply. The URL
        // itself is validated separately, because a URL Meta cannot fetch is a
        // refusal regardless of the media's size.
        MediaSource::PublicUrl(_) => None,
    }
}

/// Whether a public URL is one Meta can fetch.
///
/// Meta downloads the media itself, so `http://`, `localhost` and RFC 1918
/// addresses are requests it cannot complete — and an SSRF probe into the
/// operator's own network. The rule lives in `xpst_provider::url` so Threads and
/// TikTok's `PULL_FROM_URL` share it; the shared refusal is translated into this
/// crate's own [`Refusal`] so a surface sees one vocabulary.
#[must_use]
pub fn public_url_violation(source: &MediaSource) -> Option<Refusal> {
    let MediaSource::PublicUrl(url) = source else {
        return None;
    };
    validate_public_media_url(url)
        .err()
        .map(|refusal| Refusal::new("instagram.image.needs_public_url", refusal.message))
}

/// Whether a local file exists, is a regular file, and has bytes.
///
/// Checked for **every** local item before the first carousel child is created:
/// a missing third item would otherwise leave two orphaned child containers and
/// a parent that can never be assembled.
#[must_use]
pub fn local_file_violation(path: &Path) -> Option<Refusal> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Some(Refusal::new(
                "instagram.media.missing",
                format!(
                    "{} cannot be read ({error}). Every local file in the post is checked before \
                     the first upload, so nothing was sent.",
                    path.display()
                ),
            ))
        }
    };
    if !metadata.is_file() {
        return Some(Refusal::new(
            "instagram.media.not_a_file",
            format!("{} is not a regular file.", path.display()),
        ));
    }
    if metadata.len() == 0 {
        return Some(Refusal::new(
            "instagram.media.empty",
            format!(
                "{} is empty, so there is nothing to upload.",
                path.display()
            ),
        ));
    }
    None
}

/// Whether a path names a still image (extension only, no I/O).
#[must_use]
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .map(|suffix| suffix.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|suffix| matches!(suffix.as_str(), "jpg" | "jpeg" | "png" | "webp" | "gif"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_caption_limit_is_the_shared_table_number() {
        assert_eq!(max_caption_chars(), 2200);
    }

    #[test]
    fn caption_length_is_counted_in_utf16_code_units() {
        // A BMP character is one unit; an astral one is two.
        assert_eq!(caption_length("abc"), 3);
        assert_eq!(caption_length("é"), 1);
        assert_eq!(caption_length("🎬"), 2);
        assert_eq!(caption_length("a🎬b"), 4);
    }

    /// `H-10`: 1,200 emoji are 2,400 UTF-16 units, so they are over the limit
    /// even though they are 1,200 `char`s.
    #[test]
    fn a_caption_of_emoji_is_measured_the_way_meta_measures_it() {
        let caption = "🎬".repeat(1_200);
        assert_eq!(caption.chars().count(), 1_200);
        assert_eq!(caption_length(&caption), 2_400);
        let refusal = caption_violation(&caption).expect("2,400 units is over 2,200");
        assert_eq!(refusal.code, "instagram.caption.too_long");
        assert!(
            refusal.message.contains("UTF-16"),
            "the refusal must say which unit it counted: {}",
            refusal.message
        );
    }

    #[test]
    fn a_caption_at_the_limit_is_accepted() {
        let caption = "é".repeat(2200);
        assert!(caption_violation(&caption).is_none(), "2200 units must fit");
        let caption = "é".repeat(2201);
        assert!(caption_violation(&caption).is_some());
    }

    #[test]
    fn hashtags_are_counted_without_deduplication() {
        assert_eq!(hashtag_count("#a #b #c"), 3);
        assert_eq!(hashtag_count("#a #a"), 2);
        assert_eq!(hashtag_count("no tags here"), 0);
        assert_eq!(hashtag_count("# not a tag"), 0);
    }

    /// `H-10`: a URL fragment, a language name and an email address are not
    /// tokens.
    #[test]
    fn url_fragments_language_names_and_emails_are_not_tokens() {
        assert_eq!(hashtag_count("see https://site.com/#anchor"), 0);
        assert_eq!(hashtag_count("C#12 is a language"), 0);
        assert_eq!(hashtag_count("a#b"), 0);
        assert_eq!(mention_count("mail user@example.com"), 0);
        assert_eq!(mention_count("see https://x.com/@someone"), 0);
        // …while a real tag beside a URL still counts.
        assert_eq!(hashtag_count("https://site.com/#anchor #real"), 1);
        assert_eq!(mention_count("user@example.com @real"), 1);
    }

    #[test]
    fn thirty_hashtags_fit_and_thirty_one_do_not() {
        let ok = (0..30)
            .map(|index| format!("#tag{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(hashtag_violation(&ok).is_none());
        let too_many = format!("{ok} #again");
        assert!(hashtag_violation(&too_many).is_some());
    }

    #[test]
    fn twenty_mentions_fit_and_twenty_one_do_not() {
        let ok = (0..20)
            .map(|index| format!("@user{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(mention_violation(&ok).is_none());
        let too_many = format!("{ok} @again");
        assert!(mention_violation(&too_many).is_some());
    }

    #[test]
    fn carousel_bounds_are_ten_and_two() {
        assert!(carousel_violation(10).is_none());
        assert!(carousel_violation(11).is_some());
        assert!(carousel_violation(2).is_none());
        assert!(carousel_violation(1).is_some());
    }

    #[test]
    fn daily_cap_refuses_at_fifty_not_above_it() {
        assert!(daily_cap_violation(49).is_none());
        assert!(daily_cap_violation(50).is_some());
    }

    #[test]
    fn image_aspect_bounds_are_the_documented_ones() {
        let portrait = MediaMeasurements {
            width: Some(1080),
            height: Some(1350),
            ..MediaMeasurements::default()
        };
        assert!(image_violation(None, &portrait).is_none());

        let too_tall = MediaMeasurements {
            width: Some(1080),
            height: Some(1920),
            ..MediaMeasurements::default()
        };
        assert!(image_violation(None, &too_tall).is_some());

        let too_wide = MediaMeasurements {
            width: Some(1920),
            height: Some(900),
            ..MediaMeasurements::default()
        };
        assert!(image_violation(None, &too_wide).is_some());
    }

    /// `M-03`: a Reel and a carousel child have different envelopes.
    #[test]
    fn a_reel_and_a_carousel_child_have_different_envelopes() {
        let five_minutes = MediaMeasurements {
            duration_seconds: Some(300.0),
            ..MediaMeasurements::default()
        };
        assert!(
            video_violation(None, &five_minutes, VideoKind::Reel).is_none(),
            "a 5-minute Reel is inside the 900 s ceiling"
        );
        let refusal = video_violation(None, &five_minutes, VideoKind::CarouselChild)
            .expect("a 5-minute carousel child is over the 60 s ceiling");
        assert_eq!(refusal.code, "instagram.video.too_long");

        let two_gigabytes = MediaMeasurements {
            bytes: Some(2 * 1024 * 1024 * 1024),
            ..MediaMeasurements::default()
        };
        assert!(
            video_violation(None, &two_gigabytes, VideoKind::Reel).is_some(),
            "a 2 GB Reel is over the 1 GiB ceiling"
        );
        assert!(video_violation(None, &two_gigabytes, VideoKind::CarouselChild).is_some());
    }

    #[test]
    fn a_reel_over_the_ceiling_is_refused_and_one_at_it_is_not() {
        let too_long = MediaMeasurements {
            duration_seconds: Some(901.0),
            ..MediaMeasurements::default()
        };
        assert!(video_violation(None, &too_long, VideoKind::Reel).is_some());

        let fine = MediaMeasurements {
            duration_seconds: Some(900.0),
            ..MediaMeasurements::default()
        };
        assert!(video_violation(None, &fine, VideoKind::Reel).is_none());
    }

    /// `M-03`: `NaN` passes every `>` comparison, so it needs its own guard.
    #[test]
    fn a_nan_or_non_positive_duration_is_refused() {
        for seconds in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
            let measurements = MediaMeasurements {
                duration_seconds: Some(seconds),
                ..MediaMeasurements::default()
            };
            let refusal = video_violation(None, &measurements, VideoKind::Reel)
                .unwrap_or_else(|| panic!("{seconds} must be refused"));
            assert_eq!(refusal.code, "instagram.video.invalid_duration");
        }
    }

    /// `M-03`: a sub-3-second clip is refused locally rather than after upload.
    #[test]
    fn a_sub_three_second_video_is_refused() {
        let measurements = MediaMeasurements {
            duration_seconds: Some(2.9),
            ..MediaMeasurements::default()
        };
        let refusal = video_violation(None, &measurements, VideoKind::Reel)
            .expect("2.9 s is under Meta's 3 s floor");
        assert_eq!(refusal.code, "instagram.video.too_short");
        let measurements = MediaMeasurements {
            duration_seconds: Some(3.0),
            ..MediaMeasurements::default()
        };
        assert!(video_violation(None, &measurements, VideoKind::Reel).is_none());
    }

    /// `M-03`: a URL Meta cannot fetch is refused before any request.
    #[test]
    fn a_public_url_meta_cannot_fetch_is_refused() {
        for url in [
            "http://cdn.example.com/photo.jpg",
            "https://localhost/photo.jpg",
            "https://192.168.1.4/photo.jpg", // public-safety: allow-private-ip
        ] {
            let source = MediaSource::PublicUrl(url.to_string());
            assert!(
                public_url_violation(&source).is_some(),
                "{url} must be refused"
            );
        }
        let source = MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string());
        assert!(public_url_violation(&source).is_none());
        assert!(public_url_violation(&MediaSource::LocalFile("/tmp/a.mp4".into())).is_none());
    }

    /// `M-03`: every local file is checked before the first child is created.
    #[test]
    fn a_missing_local_file_is_refused() {
        let missing = std::env::temp_dir().join("xpst-ig-does-not-exist-12345.mp4");
        let refusal = local_file_violation(&missing).expect("a missing file is refused");
        assert_eq!(refusal.code, "instagram.media.missing");

        let empty = std::env::temp_dir().join(format!("xpst-ig-empty-{}.mp4", std::process::id()));
        std::fs::write(&empty, b"").expect("write empty file");
        let refusal = local_file_violation(&empty).expect("an empty file is refused");
        assert_eq!(refusal.code, "instagram.media.empty");
        std::fs::remove_file(&empty).ok();
    }
}
