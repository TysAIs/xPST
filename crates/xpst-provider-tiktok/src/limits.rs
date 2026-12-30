//! TikTok's documented limits, enforced conservatively.
//!
//! Every number here is read from, or pinned against, a source that already
//! exists in this workspace — the Python reference uploader
//! (`src/xpst/platforms/tiktok.py`), the shared text-limit table and video
//! envelope (`xpst_core::content`, `xpst_core::envelope`), the capability
//! matrix (`docs/PLATFORM-CAPABILITY-MATRIX.md`), and TikTok's own Content
//! Posting API documentation. Nothing is invented, and each constant carries
//! its source next to it.
//!
//! | limit | value | source |
//! |---|---|---|
//! | caption | 2,200 characters | `xpst_core::content::TEXT_LIMITS` (`tiktok`), Python `TEXT_LIMITS["tiktok"]` |
//! | title | 150 characters (truncated) | Python `caption[:150]` in `TikTokUploader.upload` |
//! | requests per minute | 6 | Python `RATE_LIMIT_PER_MIN = 6`; TikTok Content Posting API guide |
//! | video duration | ≤ 600 s | `xpst_core::envelope` (`tiktok`), Python `VideoEnvelope` |
//! | video size | ≤ 1 GiB | `xpst_core::envelope` (`tiktok`), Python `VideoEnvelope` |
//! | video containers | `.mp4`, `.mov` | `xpst_core::envelope` (`tiktok`) |
//! | video codec | h264 | `xpst_core::envelope` (`tiktok`) |
//! | chunk size | 5 MiB – 64 MiB (final chunk ≤ 128 MiB) | TikTok Media Transfer Guide |
//! | chunks per video | 1 – 1,000 | TikTok Media Transfer Guide |
//! | pending drafts | 5 per 24 h | Python `TikTokUploader._upload_as_draft` docstring |
//! | status poll | first 5 s, max interval 60 s, max total 300 s | TikTok Track Post Status guide ("space out your requests"; 30 requests/min per token) |
//!
//! # Caption truncation is the Python behaviour, not a refusal
//!
//! The Python connector refuses a caption longer than 2,200 characters
//! (`TIKTOK_CAPTION_TOO_LONG`) and truncates the *title* it sends to 150
//! characters (`caption[:150]`). The Rust crate mirrors both exactly:
//! [`caption_violation`] refuses, and [`title_for`] is the one place the 150
//! character cut happens.

use std::path::Path;

use xpst_core::content::text_limit;
use xpst_core::envelope::{video_envelope, MediaMeasurements};

use crate::error::Refusal;
use crate::media::MediaSource;

/// The platform key used by the shared capability tables.
pub const PLATFORM: &str = "tiktok";

/// Caption ceiling, in characters (Unicode scalar values).
///
/// Read from the shared table (`xpst_core::content::text_limit`) rather than
/// restated, so the preflight, the capability document and this enforcement
/// cannot drift apart. The fallback exists only so this function is total.
#[must_use]
pub fn max_caption_chars() -> usize {
    text_limit(PLATFORM).unwrap_or(2200)
}

/// The longest `post_info.title` TikTok accepts.
///
/// Python `TikTokUploader.upload` sends `"title": caption[:150]`; the caption
/// itself may be up to 2,200 characters, so the title is a truncated prefix,
/// never a refusal.
pub const TITLE_MAX_CHARS: usize = 150;

/// Requests per minute per user, enforced server-side by TikTok.
///
/// Python `TikTokUploader.RATE_LIMIT_PER_MIN = 6`; the Content Posting API
/// guide states the same figure.
pub const RATE_LIMIT_PER_MIN: u32 = 6;

/// Longest video TikTok will accept, from the shared envelope.
///
/// Python `VideoEnvelope` for `tiktok`: `max_duration_seconds=600` (10 minutes).
pub const MAX_VIDEO_DURATION_SECONDS: u64 = 600;

/// Largest video TikTok will accept — 1 GiB.
///
/// Python `VideoEnvelope` for `tiktok`: `max_bytes=1024 * 1024 * 1024`.
pub const MAX_VIDEO_BYTES: u64 = 1024 * 1024 * 1024;

/// Smallest chunk TikTok accepts, except for a video smaller than this (which
/// is sent whole with `chunk_size` equal to its size).
///
/// TikTok Media Transfer Guide: "Each chunk must be at least 5 MB".
pub const MIN_CHUNK_BYTES: u64 = 5 * 1024 * 1024;

/// Largest chunk TikTok accepts, except for the final chunk (up to 128 MiB).
///
/// TikTok Media Transfer Guide: "no greater than 64 MB".
pub const MAX_CHUNK_BYTES: u64 = 64 * 1024 * 1024;

/// Largest final chunk TikTok accepts.
///
/// TikTok Media Transfer Guide: "the final chunk can be larger than
/// `chunk_size`, up to 128 MB, to include the trailing bytes".
pub const MAX_FINAL_CHUNK_BYTES: u64 = 128 * 1024 * 1024;

/// Most chunks one video may be split into.
///
/// TikTok Media Transfer Guide: "A video can have from 1 to 1,000 chunks."
pub const MAX_CHUNKS: u64 = 1000;

/// Pending inbox drafts TikTok allows per 24 hours.
///
/// Python `TikTokUploader._upload_as_draft` docstring: "≤5 pending drafts per
/// 24h". Not enforced locally (TikTok owns the counter); carried so a surface
/// can say it.
pub const MAX_PENDING_DRAFTS_PER_DAY: u32 = 5;

/// First delay between status checks, in milliseconds.
///
/// TikTok's Track Post Status guide recommends polling every 5 seconds and
/// notes the per-token limit of 30 requests per minute.
pub const POLL_FIRST_DELAY_MS: u64 = 5_000;

/// Largest delay between status checks, in milliseconds.
pub const POLL_MAX_INTERVAL_MS: u64 = 60_000;

/// Total time the status poll may spend, in milliseconds.
///
/// Five minutes: long enough for a 1 GiB upload to finish processing (TikTok's
/// guide: "1 GB: about one minute") and for moderation to complete in the
/// common case, short enough that a wedged publish is reported as unconfirmed
/// rather than held forever. Moderation can take hours; the caller resumes by
/// reading the status back.
pub const POLL_MAX_TOTAL_MS: u64 = 300_000;

/// The caption as `post_info.title` will receive it: cut to
/// [`TITLE_MAX_CHARS`] characters on a character boundary.
///
/// Mirrors Python's `caption[:150]`. A byte slice would panic on a multi-byte
/// character, so the cut is taken by characters.
#[must_use]
pub fn title_for(caption: &str) -> String {
    caption.chars().take(TITLE_MAX_CHARS).collect()
}

/// Whether a caption is past TikTok's limit.
///
/// The caption is refused, never truncated: a shortened caption is a caption
/// the user never wrote. The code and wording mirror Python's
/// `TIKTOK_CAPTION_TOO_LONG`.
#[must_use]
pub fn caption_violation(caption: &str) -> Option<Refusal> {
    let limit = max_caption_chars();
    let length = caption.chars().count();
    if length > limit {
        return Some(Refusal::new(
            "TIKTOK_CAPTION_TOO_LONG",
            format!(
                "TIKTOK_CAPTION_TOO_LONG: {length} characters exceeds the {limit}-character \
                 limit for tiktok; xPST will not truncate it. Shorten the caption, or give \
                 tiktok its own with --caption-for tiktok='…' (MCP: overrides)."
            ),
        ));
    }
    None
}

/// Whether a video violates TikTok's envelope.
///
/// The numbers come from the shared registry (`xpst_core::envelope`), which is
/// itself ported from `src/xpst/content.py`: MP4/MOV, H.264, ≤ 600 s, ≤ 1 GiB.
/// A non-finite or non-positive duration is a measured-and-impossible value and
/// is refused rather than treated as "fits" (`NaN > cap` is false).
#[must_use]
pub fn video_violation(path: Option<&Path>, measurements: &MediaMeasurements) -> Option<Refusal> {
    let envelope = video_envelope(PLATFORM)?;

    if measurements.size_bytes == Some(0) {
        return Some(Refusal::new(
            "tiktok.video.empty",
            "The video file is empty; there is nothing for TikTok to publish.",
        ));
    }

    if let Some(path) = path {
        if let Some(suffix) = path.extension() {
            let dotted = format!(".{}", suffix.to_string_lossy().to_ascii_lowercase());
            if !envelope.containers.iter().any(|allowed| *allowed == dotted) {
                return Some(Refusal::new(
                    "tiktok.video.unsupported_container",
                    format!(
                        "TikTok videos must be {}; this file is {dotted}.",
                        envelope.containers.join(" or ")
                    ),
                ));
            }
        }
    }

    if let Some(seconds) = measurements.duration_s {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Some(Refusal::new(
                "tiktok.video.invalid_duration",
                format!(
                    "The video's duration measured as {seconds}, which is not a real duration. \
                     Re-probe the file (or re-encode it) before publishing."
                ),
            ));
        }
        if let Some(cap) = envelope.max_duration_seconds {
            if seconds > f64::from(cap) {
                return Some(Refusal::new(
                    "tiktok.video.too_long",
                    format!(
                        "The video is {seconds:.0}s; TikTok videos stop at {cap}s (10 minutes)."
                    ),
                ));
            }
        }
    }

    if let (Some(bytes), Some(limit)) = (measurements.size_bytes, envelope.max_bytes) {
        if bytes > limit {
            return Some(Refusal::new(
                "tiktok.video.too_large",
                format!(
                    "The video is {:.2} GB; TikTok accepts at most {:.2} GB.",
                    bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    limit as f64 / (1024.0 * 1024.0 * 1024.0)
                ),
            ));
        }
    }

    None
}

/// Whether a media source is a local file that does not exist.
///
/// Python `_validate_video` raises `FileNotFoundError` before any request is
/// made; the Rust crate refuses the same way, at preflight, so a missing file
/// never reaches the transport.
#[must_use]
pub fn media_missing_violation(source: &MediaSource) -> Option<Refusal> {
    let MediaSource::LocalFile(path) = source else {
        return None;
    };
    if path.exists() {
        return None;
    }
    Some(Refusal::new(
        "TIKTOK_MEDIA_NOT_FOUND",
        format!("TIKTOK_MEDIA_NOT_FOUND: no such file: {}", path.display()),
    ))
}

/// How one video is split into `FILE_UPLOAD` chunks.
///
/// TikTok's Media Transfer Guide: `total_chunk_count` must equal
/// `video_size / chunk_size` rounded down; each chunk is 5–64 MiB except the
/// final one (up to 128 MiB); a video smaller than 5 MiB is sent whole with
/// `chunk_size` equal to its size; a video larger than 64 MiB must be sent in
/// more than one chunk.
///
/// The Python reference always sends `chunk_size = video_size` and
/// `total_chunk_count = 1`, which is the same shape for any video up to 64 MiB
/// and violates TikTok's chunk rule above it. This crate follows the documented
/// rule: one chunk up to 64 MiB, otherwise `min(64 MiB, size / 2)` chunks with
/// the remainder merged into the final chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkPlan {
    pub video_size: u64,
    pub chunk_size: u64,
    pub total_chunk_count: u64,
}

impl ChunkPlan {
    /// The plan for a video of `video_size` bytes, or `None` when the size
    /// cannot be expressed as a legal chunk plan (zero bytes, or more than
    /// [`MAX_CHUNKS`] chunks).
    #[must_use]
    pub fn for_size(video_size: u64) -> Option<Self> {
        if video_size == 0 {
            return None;
        }
        if video_size <= MAX_CHUNK_BYTES {
            return Some(Self {
                video_size,
                chunk_size: video_size,
                total_chunk_count: 1,
            });
        }
        // A video larger than 64 MiB must be sent in more than one chunk, and
        // `total_chunk_count` is `video_size / chunk_size` rounded down. A
        // 64 MiB chunk size would give one chunk for anything up to 128 MiB, so
        // the chunk size is halved for that band: `min(64 MiB, size / 2)` is at
        // least 32 MiB (above the 5 MiB floor) and yields at least two chunks.
        let chunk_size = MAX_CHUNK_BYTES.min(video_size / 2);
        let total_chunk_count = video_size / chunk_size;
        if !(2..=MAX_CHUNKS).contains(&total_chunk_count) {
            return None;
        }
        // The final chunk carries the remainder on top of its own `chunk_size`
        // slice; it must stay inside TikTok's 128 MiB final-chunk ceiling.
        let remainder = video_size % chunk_size;
        if remainder > 0 && chunk_size + remainder > MAX_FINAL_CHUNK_BYTES {
            return None;
        }
        Some(Self {
            video_size,
            chunk_size,
            total_chunk_count,
        })
    }

    /// The byte range `(first, last)` of chunk `index` (0-based), inclusive.
    #[must_use]
    pub fn range(&self, index: u64) -> Option<(u64, u64)> {
        if index >= self.total_chunk_count {
            return None;
        }
        let first = index * self.chunk_size;
        let last = if index + 1 == self.total_chunk_count {
            self.video_size - 1
        } else {
            first + self.chunk_size - 1
        };
        Some((first, last))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_caption_limit_is_the_shared_table_number() {
        assert_eq!(max_caption_chars(), 2200);
        assert_eq!(text_limit(PLATFORM), Some(2200));
    }

    #[test]
    fn the_video_limits_are_the_shared_envelope_numbers() {
        let envelope = video_envelope(PLATFORM).expect("tiktok has an envelope row");
        assert_eq!(envelope.max_duration_seconds, Some(600));
        assert_eq!(envelope.max_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(MAX_VIDEO_DURATION_SECONDS, 600);
        assert_eq!(MAX_VIDEO_BYTES, 1024 * 1024 * 1024);
        assert_eq!(envelope.containers, &[".mp4", ".mov"]);
    }

    #[test]
    fn the_rate_limit_and_poll_constants_match_the_reference() {
        assert_eq!(RATE_LIMIT_PER_MIN, 6);
        assert_eq!(TITLE_MAX_CHARS, 150);
        assert_eq!(POLL_FIRST_DELAY_MS, 5_000);
        assert_eq!(POLL_MAX_INTERVAL_MS, 60_000);
        assert_eq!(POLL_MAX_TOTAL_MS, 300_000);
    }

    #[test]
    fn a_caption_at_the_limit_is_accepted_and_one_over_is_refused() {
        assert!(caption_violation(&"a".repeat(2200)).is_none());
        let refusal = caption_violation(&"a".repeat(2201)).expect("2201 is over the limit");
        assert_eq!(refusal.code, "TIKTOK_CAPTION_TOO_LONG");
        assert!(refusal.message.contains("2201"), "{}", refusal.message);
        assert!(refusal.message.contains("2200"), "{}", refusal.message);
        assert!(
            refusal.message.contains("will not truncate"),
            "{}",
            refusal.message
        );
    }

    #[test]
    fn the_title_is_cut_to_one_hundred_and_fifty_characters() {
        assert_eq!(title_for(&"b".repeat(200)).chars().count(), 150);
        assert_eq!(title_for("short"), "short");
        // Multi-byte characters are cut by character, never mid-byte.
        assert_eq!(title_for(&"é".repeat(200)).chars().count(), 150);
    }

    #[test]
    fn a_video_at_the_ceiling_is_accepted_and_one_over_is_refused() {
        let at_cap = MediaMeasurements {
            duration_s: Some(600.0),
            size_bytes: Some(1024 * 1024 * 1024),
            width: None,
            height: None,
        };
        assert!(video_violation(None, &at_cap).is_none());

        let too_long = MediaMeasurements {
            duration_s: Some(600.5),
            ..at_cap
        };
        let refusal = video_violation(None, &too_long).expect("600.5 s is over the 600 s cap");
        assert_eq!(refusal.code, "tiktok.video.too_long");

        let too_large = MediaMeasurements {
            size_bytes: Some(1024 * 1024 * 1024 + 1),
            ..at_cap
        };
        let refusal = video_violation(None, &too_large).expect("1 GiB + 1 byte is over the cap");
        assert_eq!(refusal.code, "tiktok.video.too_large");
    }

    #[test]
    fn a_nan_or_non_positive_duration_is_refused() {
        for seconds in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
            let measurements = MediaMeasurements {
                duration_s: Some(seconds),
                size_bytes: None,
                width: None,
                height: None,
            };
            let refusal = video_violation(None, &measurements)
                .unwrap_or_else(|| panic!("{seconds} must be refused"));
            assert_eq!(refusal.code, "tiktok.video.invalid_duration");
        }
    }

    #[test]
    fn a_non_mp4_container_is_refused_by_extension() {
        let measurements = MediaMeasurements {
            duration_s: Some(10.0),
            size_bytes: Some(1024),
            width: None,
            height: None,
        };
        let refusal = video_violation(Some(Path::new("/tmp/clip.avi")), &measurements)
            .expect("avi is not a TikTok container");
        assert_eq!(refusal.code, "tiktok.video.unsupported_container");
        assert!(video_violation(Some(Path::new("/tmp/clip.mp4")), &measurements).is_none());
    }

    #[test]
    fn a_missing_local_file_is_refused_before_any_request() {
        let source = MediaSource::LocalFile(PathBuf::from("/nonexistent/xpst-tiktok/clip.mp4"));
        let refusal = media_missing_violation(&source).expect("a missing file is refused");
        assert_eq!(refusal.code, "TIKTOK_MEDIA_NOT_FOUND");
        assert!(refusal
            .message
            .starts_with("TIKTOK_MEDIA_NOT_FOUND: no such file:"));
    }

    #[test]
    fn a_small_video_is_one_chunk_equal_to_its_size() {
        let plan = ChunkPlan::for_size(1024).expect("a 1 KiB video is one chunk");
        assert_eq!(plan.chunk_size, 1024);
        assert_eq!(plan.total_chunk_count, 1);
        assert_eq!(plan.range(0), Some((0, 1023)));
        assert_eq!(plan.range(1), None);
    }

    #[test]
    fn a_video_at_the_single_chunk_ceiling_is_one_chunk() {
        let plan = ChunkPlan::for_size(MAX_CHUNK_BYTES).expect("64 MiB is one chunk");
        assert_eq!(plan.chunk_size, MAX_CHUNK_BYTES);
        assert_eq!(plan.total_chunk_count, 1);
    }

    #[test]
    fn a_large_video_is_split_into_sixty_four_mib_chunks_with_the_remainder_last() {
        // 200 MiB: floor(200/64) = 3 chunks; the last carries 64 + 8 MiB.
        let size = 200 * 1024 * 1024;
        let plan = ChunkPlan::for_size(size).expect("200 MiB is a legal plan");
        assert_eq!(plan.chunk_size, MAX_CHUNK_BYTES);
        assert_eq!(plan.total_chunk_count, 3);
        assert_eq!(plan.range(0), Some((0, MAX_CHUNK_BYTES - 1)));
        assert_eq!(
            plan.range(1),
            Some((MAX_CHUNK_BYTES, 2 * MAX_CHUNK_BYTES - 1))
        );
        let (first, last) = plan.range(2).expect("the final chunk");
        assert_eq!(first, 2 * MAX_CHUNK_BYTES);
        assert_eq!(last, size - 1);
        assert!(last - first < MAX_FINAL_CHUNK_BYTES);
    }

    #[test]
    fn a_zero_byte_video_has_no_chunk_plan() {
        assert_eq!(ChunkPlan::for_size(0), None);
    }
}
