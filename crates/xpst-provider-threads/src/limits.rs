//! Threads' documented limits, enforced conservatively.
//!
//! Every number here is read from, or pinned against, a source that already
//! exists in this workspace — the shared text-limit table, the shared video
//! envelope, and the Python reference uploader (`src/xpst/platforms/threads.py`).
//! Nothing is invented, and each constant carries its source next to it.
//!
//! | limit | value | source |
//! |---|---|---|
//! | text | 500 characters | `xpst_core::content::TEXT_LIMITS` (`threads`), Python `TEXT_LIMITS["threads"]` |
//! | posts per 24 h | 250 | `docs/PLATFORM-CAPABILITY-MATRIX.md` §5; Python `RATE_LIMIT_PER_DAY = 250` |
//! | video duration | ≤ 300 s | `xpst_core::envelope` (`threads`), Python `MAX_VIDEO_DURATION_SECONDS = 300` |
//! | video size | ≤ 1 GiB | `xpst_core::envelope` (`threads`), Python `MAX_VIDEO_SIZE_GB = 1` |
//! | container poll | first 2 s, max interval 60 s, max total 300 s | Python `_CONTAINER_POLL_*` constants |
//!
//! # Media transport is a refusal, not a limit
//!
//! Threads has no upload endpoint: the container takes a `video_url` and Meta
//! fetches it from a public server. A local file therefore cannot be published
//! at all, and the refusal is the shared one from `xpst_core::preflight`
//! (`THREADS_NEEDS_URL` + `THREADS_PUBLIC_URL_REQUIREMENT`), so the planner, the
//! uploader and this crate report the same code and the same sentence.

use std::path::Path;

use xpst_core::content::text_limit;
use xpst_core::envelope::{video_envelope, MediaMeasurements};
use xpst_core::preflight::media_transport_blocker;
use xpst_provider::url::validate_public_media_url;

use crate::error::Refusal;
use crate::media::MediaSource;

/// The platform key used by the shared capability tables.
pub const PLATFORM: &str = "threads";

/// Text ceiling, in characters (Unicode scalar values).
///
/// Read from the shared table (`xpst_core::content::text_limit`) rather than
/// restated, so the preflight, the capability document and this enforcement
/// cannot drift apart. The fallback exists only so this function is total.
///
/// Meta's own documentation notes that emoji are counted as their UTF-8 bytes;
/// the Python reference (`ThreadsUploader.MAX_TEXT_LENGTH`, `len(text)`) counts
/// code points, and this crate mirrors the reference so the two engines agree on
/// what is publishable. A future tightening to the byte count would be a
/// deliberate change in both engines, not a silent divergence here.
#[must_use]
pub fn max_text_chars() -> usize {
    text_limit(PLATFORM).unwrap_or(500)
}

/// API-published posts per 24 hours.
///
/// `docs/PLATFORM-CAPABILITY-MATRIX.md` §5: "250 posts/24h, 1,000 replies/24h,
/// 100 deletes/24h". Python `ThreadsUploader.RATE_LIMIT_PER_DAY = 250`.
pub const MAX_POSTS_PER_DAY: u32 = 250;

/// Longest video Meta will accept, from the shared envelope.
///
/// Python `ThreadsUploader.MAX_VIDEO_DURATION_SECONDS = 300`; the shared
/// `xpst_core::envelope` row for `threads` carries the same number.
pub const MAX_VIDEO_DURATION_SECONDS: u64 = 300;

/// Largest video Meta will accept — 1 GiB.
///
/// Python `ThreadsUploader.MAX_VIDEO_SIZE_GB = 1`; the shared envelope row for
/// `threads` carries `1024 * 1024 * 1024`.
pub const MAX_VIDEO_BYTES: u64 = 1024 * 1024 * 1024;

/// First delay between container status checks, in milliseconds.
///
/// Python `_CONTAINER_POLL_FIRST_DELAY_SECONDS = 2.0`: faster at first so a
/// container that is already ready publishes without a needless wait.
pub const POLL_FIRST_DELAY_MS: u64 = 2_000;

/// Largest delay between container status checks, in milliseconds.
///
/// Python `_CONTAINER_POLL_MAX_INTERVAL_SECONDS = 60.0`: the cadence Meta's
/// publishing guidance suggests.
pub const POLL_MAX_INTERVAL_MS: u64 = 60_000;

/// Total time the container poll may spend, in milliseconds.
///
/// Python `_CONTAINER_POLL_MAX_SECONDS = 300.0`: Meta recommends polling "no
/// more than ~5 minutes".
pub const POLL_MAX_TOTAL_MS: u64 = 300_000;

/// Whether a text post is empty or past Threads' limit.
///
/// The text is sent **verbatim**: empty text, or text past the limit, is refused
/// with an explicit error naming the limit — never truncated. The codes and
/// wording mirror Python's `PlatformUploader._text_limit_violation`.
#[must_use]
pub fn text_violation(text: &str) -> Option<Refusal> {
    if text.trim().is_empty() {
        return Some(Refusal::new(
            "THREADS_TEXT_EMPTY",
            "THREADS_TEXT_EMPTY: a text post cannot be empty.",
        ));
    }
    let limit = max_text_chars();
    let length = text.chars().count();
    if length > limit {
        return Some(Refusal::new(
            "THREADS_TEXT_TOO_LONG",
            format!(
                "THREADS_TEXT_TOO_LONG: {length} characters exceeds the {limit}-character \
                 limit for threads; xPST will not truncate a post. Shorten the text."
            ),
        ));
    }
    None
}

/// Whether a video caption is past Threads' limit.
///
/// Python `ThreadsUploader.upload` refuses an over-long caption rather than
/// truncating it, with `THREADS_CAPTION_TOO_LONG`. An empty caption is allowed
/// on a video post (the media is the content).
#[must_use]
pub fn caption_violation(caption: &str) -> Option<Refusal> {
    let limit = max_text_chars();
    let length = caption.chars().count();
    if length > limit {
        return Some(Refusal::new(
            "THREADS_CAPTION_TOO_LONG",
            format!(
                "THREADS_CAPTION_TOO_LONG: {length} characters exceeds the {limit}-character \
                 limit for Threads. Shorten the caption."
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
            "threads.daily_cap.reached",
            format!(
                "This account has already published {posts_in_last_24h} posts in the last 24 \
                 hours and xPST stops at {MAX_POSTS_PER_DAY}. Wait for the window to roll over \
                 — retrying now fails after the container is created."
            ),
        )
    })
}

/// The refusal for a local file on a URL-fetch destination.
///
/// Delegates to the shared planner rule (`xpst_core::preflight::
/// media_transport_blocker`) so the code (`THREADS_NEEDS_URL`) and the sentence
/// (`THREADS_PUBLIC_URL_REQUIREMENT`) are the same ones the preflight plan and
/// the Python uploader report. A public URL is accepted here; its shape is
/// checked separately by [`public_url_violation`].
#[must_use]
pub fn local_file_refusal(source: &MediaSource) -> Option<Refusal> {
    let MediaSource::LocalFile(path) = source else {
        return None;
    };
    let (code, message) = media_transport_blocker(PLATFORM, &path.to_string_lossy())?;
    Some(Refusal::new(code, message))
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
        .map(|refusal| Refusal::new("threads.media.invalid_public_url", refusal.message))
}

/// Whether a video violates Threads' envelope.
///
/// The numbers come from the shared registry (`xpst_core::envelope`), which is
/// itself ported from `src/xpst/content.py`: MP4/MOV, H.264, ≤ 300 s, ≤ 1 GiB.
/// A non-finite or non-positive duration is a measured-and-impossible value and
/// is refused rather than treated as "fits" (`NaN > cap` is false).
#[must_use]
pub fn video_violation(path: Option<&Path>, measurements: &MediaMeasurements) -> Option<Refusal> {
    let envelope = video_envelope(PLATFORM)?;

    if measurements.size_bytes == Some(0) {
        return Some(Refusal::new(
            "threads.video.empty",
            "The video file is empty; there is nothing for Threads to fetch.",
        ));
    }

    if let Some(path) = path {
        if let Some(suffix) = path.extension() {
            let dotted = format!(".{}", suffix.to_string_lossy().to_ascii_lowercase());
            if !envelope.containers.iter().any(|allowed| *allowed == dotted) {
                return Some(Refusal::new(
                    "threads.video.unsupported_container",
                    format!(
                        "Threads videos must be {}; this file is {dotted}.",
                        envelope.containers.join(" or ")
                    ),
                ));
            }
        }
    }

    if let Some(seconds) = measurements.duration_s {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Some(Refusal::new(
                "threads.video.invalid_duration",
                format!(
                    "The video's duration measured as {seconds}, which is not a real duration. \
                     Re-probe the file (or re-encode it) before publishing."
                ),
            ));
        }
        if let Some(cap) = envelope.max_duration_seconds {
            if seconds > f64::from(cap) {
                return Some(Refusal::new(
                    "threads.video.too_long",
                    format!(
                        "The video is {seconds:.0}s; Threads videos stop at {cap}s (5 minutes)."
                    ),
                ));
            }
        }
    }

    if let (Some(bytes), Some(limit)) = (measurements.size_bytes, envelope.max_bytes) {
        if bytes > limit {
            return Some(Refusal::new(
                "threads.video.too_large",
                format!(
                    "The video is {:.2} GB; Threads accepts at most {:.2} GB.",
                    bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    limit as f64 / (1024.0 * 1024.0 * 1024.0)
                ),
            ));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_text_limit_is_the_shared_table_number() {
        assert_eq!(max_text_chars(), 500);
        assert_eq!(text_limit(PLATFORM), Some(500));
    }

    #[test]
    fn the_video_limits_are_the_shared_envelope_numbers() {
        let envelope = video_envelope(PLATFORM).expect("threads has an envelope row");
        assert_eq!(envelope.max_duration_seconds, Some(300));
        assert_eq!(envelope.max_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(MAX_VIDEO_DURATION_SECONDS, 300);
        assert_eq!(MAX_VIDEO_BYTES, 1024 * 1024 * 1024);
        assert_eq!(envelope.containers, &[".mp4", ".mov"]);
    }

    #[test]
    fn the_poll_ladder_constants_match_the_python_reference() {
        assert_eq!(POLL_FIRST_DELAY_MS, 2_000);
        assert_eq!(POLL_MAX_INTERVAL_MS, 60_000);
        assert_eq!(POLL_MAX_TOTAL_MS, 300_000);
        assert_eq!(MAX_POSTS_PER_DAY, 250);
    }

    #[test]
    fn an_empty_text_post_is_refused_with_the_python_code() {
        let refusal = text_violation("   ").expect("whitespace-only text is empty");
        assert_eq!(refusal.code, "THREADS_TEXT_EMPTY");
        assert!(refusal.message.contains("cannot be empty"));
    }

    #[test]
    fn five_hundred_characters_fit_and_five_hundred_and_one_do_not() {
        let ok = "é".repeat(500);
        assert!(text_violation(&ok).is_none(), "500 characters must fit");
        let too_long = "é".repeat(501);
        let refusal = text_violation(&too_long).expect("501 characters is over the limit");
        assert_eq!(refusal.code, "THREADS_TEXT_TOO_LONG");
        assert!(refusal.message.contains("501"), "{}", refusal.message);
        assert!(refusal.message.contains("500"), "{}", refusal.message);
        assert!(
            refusal.message.contains("will not truncate"),
            "{}",
            refusal.message
        );
    }

    #[test]
    fn a_caption_at_the_limit_is_accepted_and_one_over_is_refused() {
        assert!(caption_violation(&"a".repeat(500)).is_none());
        let refusal = caption_violation(&"a".repeat(501)).expect("501 is over the limit");
        assert_eq!(refusal.code, "THREADS_CAPTION_TOO_LONG");
        assert!(
            caption_violation("").is_none(),
            "an empty caption is allowed"
        );
    }

    #[test]
    fn daily_cap_refuses_at_two_hundred_fifty_not_above_it() {
        assert!(daily_cap_violation(249).is_none());
        assert!(daily_cap_violation(250).is_some());
    }

    #[test]
    fn a_local_file_is_refused_with_the_shared_planner_code_and_sentence() {
        let source = MediaSource::LocalFile(PathBuf::from("/home/someone/clip.mp4"));
        let refusal = local_file_refusal(&source).expect("a local file must be refused");
        assert_eq!(refusal.code, "THREADS_NEEDS_URL");
        assert_eq!(
            refusal.message,
            xpst_core::content::THREADS_PUBLIC_URL_REQUIREMENT
        );
        assert!(refusal.message.contains("no upload endpoint"));
        assert!(refusal.message.contains("public server"));
        assert!(refusal
            .message
            .contains("post this content from the Threads app"));
    }

    #[test]
    fn a_public_url_is_not_refused_by_the_local_file_rule() {
        let source = MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string());
        assert!(local_file_refusal(&source).is_none());
    }

    #[test]
    fn a_public_url_meta_cannot_fetch_is_refused() {
        for url in [
            "http://cdn.example.com/clip.mp4",
            "https://localhost/clip.mp4",
            "https://192.168.1.4/clip.mp4", // public-safety: allow-private-ip
        ] {
            let source = MediaSource::PublicUrl(url.to_string());
            assert!(
                public_url_violation(&source).is_some(),
                "{url} must be refused"
            );
        }
        let source = MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string());
        assert!(public_url_violation(&source).is_none());
        assert!(public_url_violation(&MediaSource::LocalFile("/tmp/a.mp4".into())).is_none());
    }

    #[test]
    fn a_video_at_the_ceiling_is_accepted_and_one_over_is_refused() {
        let at_cap = MediaMeasurements {
            duration_s: Some(300.0),
            size_bytes: Some(1024 * 1024 * 1024),
            width: None,
            height: None,
        };
        assert!(video_violation(None, &at_cap).is_none());

        let too_long = MediaMeasurements {
            duration_s: Some(300.5),
            ..at_cap
        };
        let refusal = video_violation(None, &too_long).expect("300.5 s is over the 300 s cap");
        assert_eq!(refusal.code, "threads.video.too_long");

        let too_large = MediaMeasurements {
            size_bytes: Some(1024 * 1024 * 1024 + 1),
            ..at_cap
        };
        let refusal = video_violation(None, &too_large).expect("1 GiB + 1 byte is over the cap");
        assert_eq!(refusal.code, "threads.video.too_large");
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
            assert_eq!(refusal.code, "threads.video.invalid_duration");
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
            .expect("avi is not a Threads container");
        assert_eq!(refusal.code, "threads.video.unsupported_container");
        assert!(video_violation(Some(Path::new("/tmp/clip.mp4")), &measurements).is_none());
    }
}
