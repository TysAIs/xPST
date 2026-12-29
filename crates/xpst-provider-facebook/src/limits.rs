//! Facebook Page's documented limits, enforced conservatively.
//!
//! Every number here is read from, or pinned against, a source that already
//! exists in this workspace — the Python reference connector
//! (`src/xpst/platforms/facebook.py`), the shared video envelope
//! (`xpst_core::envelope`), and the capability matrix
//! (`docs/PLATFORM-CAPABILITY-MATRIX.md`). Nothing is invented, and each
//! constant carries its source next to it.
//!
//! | limit | value | source |
//! |---|---|---|
//! | caption / message | 63,206 characters | Python `MAX_CAPTION_LENGTH = 63206` |
//! | Page list requests | 10 | Python `MAX_PAGE_LIST_REQUESTS = 10` |
//! | video duration | ≤ 14,400 s (4 h) | `xpst_core::envelope` (`facebook`), Python `VideoEnvelope` |
//! | video size | ≤ 10 GiB | `xpst_core::envelope` (`facebook`) |
//! | video containers | `.mp4`, `.mov` | `xpst_core::envelope` (`facebook`) |
//! | video codec | h264 | `xpst_core::envelope` (`facebook`) |
//!
//! # Caption truncation is the Python behaviour, not a refusal
//!
//! The Python connector truncates a caption to `MAX_CAPTION_LENGTH` rather than
//! refusing it (`caption[:MAX_CAPTION_LENGTH]`), and the Rust crate mirrors that
//! exactly: [`truncate_caption`] is the one place the cut happens, and the
//! parity test asserts the request carries the truncated value. A refusal here
//! would be a behaviour change, not a port.

use std::path::Path;

use xpst_core::envelope::{video_envelope, MediaMeasurements};

use crate::error::Refusal;
use crate::media::MediaSource;

/// The platform key used by the shared capability tables.
pub const PLATFORM: &str = "facebook";

/// Facebook feed text limit, in characters (Unicode scalar values).
///
/// Python `MAX_CAPTION_LENGTH = 63206`. The Graph API counts characters, and
/// the Python connector slices `caption[:MAX_CAPTION_LENGTH]`; this crate does
/// the same.
pub const MAX_CAPTION_LENGTH: usize = 63_206;

/// Hard bound on `/me/accounts` pagination.
///
/// Python `MAX_PAGE_LIST_REQUESTS = 10`. A Page list is small; a loop that
/// never terminates is worse than a truncated list.
pub const MAX_PAGE_LIST_REQUESTS: usize = 10;

/// The fields requested from `/me/accounts` — the Page list *with* each Page's
/// access token, so discovery and token acquisition are one round trip.
///
/// Python `ME_ACCOUNTS_FIELDS = "id,name,category,tasks,link,access_token"`.
pub const ME_ACCOUNTS_FIELDS: &str = "id,name,category,tasks,link,access_token";

/// The fields requested from `GET /<page-id>` for identity/health.
///
/// Python `fetch_page` asks for `id,name,category,link,username,followers_count`.
pub const PAGE_FIELDS: &str = "id,name,category,link,username,followers_count";

/// The fields requested from `GET /<page-id>/feed` when reconciling a lost
/// publish answer.
///
/// The Graph API's feed edge returns `id`, `message` (text posts), `created_time`
/// and `permalink_url`; a video post carries `description` instead of `message`,
/// so both are requested.
pub const FEED_FIELDS: &str = "id,message,description,created_time,permalink_url";

/// The page size for the feed read-back.
pub const FEED_LIMIT: usize = 25;

/// Longest video Meta will accept, from the shared envelope.
///
/// Python `VideoEnvelope` for `facebook`: `max_duration_seconds=14_400` (4 h).
pub const MAX_VIDEO_DURATION_SECONDS: u64 = 14_400;

/// Largest video Meta will accept — 10 GiB.
///
/// Python `VideoEnvelope` for `facebook`: `max_bytes=10 * 1024**3`.
pub const MAX_VIDEO_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// The caption as the Graph API will receive it: cut to
/// [`MAX_CAPTION_LENGTH`] characters on a character boundary.
///
/// Mirrors Python's `caption[:MAX_CAPTION_LENGTH]`. A byte slice would panic on
/// a multi-byte character, so the cut is taken by characters.
#[must_use]
pub fn truncate_caption(caption: &str) -> String {
    caption.chars().take(MAX_CAPTION_LENGTH).collect()
}

/// Whether a video violates Facebook's envelope.
///
/// The numbers come from the shared registry (`xpst_core::envelope`), which is
/// itself ported from `src/xpst/content.py`: MP4/MOV, H.264, ≤ 4 h, ≤ 10 GiB.
/// A non-finite or non-positive duration is a measured-and-impossible value and
/// is refused rather than treated as "fits" (`NaN > cap` is false).
#[must_use]
pub fn video_violation(path: Option<&Path>, measurements: &MediaMeasurements) -> Option<Refusal> {
    let envelope = video_envelope(PLATFORM)?;

    if measurements.size_bytes == Some(0) {
        return Some(Refusal::new(
            "facebook.video.empty",
            "The video file is empty; there is nothing for Facebook to publish.",
        ));
    }

    if let Some(path) = path {
        if let Some(suffix) = path.extension() {
            let dotted = format!(".{}", suffix.to_string_lossy().to_ascii_lowercase());
            if !envelope.containers.iter().any(|allowed| *allowed == dotted) {
                return Some(Refusal::new(
                    "facebook.video.unsupported_container",
                    format!(
                        "Facebook videos must be {}; this file is {dotted}.",
                        envelope.containers.join(" or ")
                    ),
                ));
            }
        }
    }

    if let Some(seconds) = measurements.duration_s {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Some(Refusal::new(
                "facebook.video.invalid_duration",
                format!(
                    "The video's duration measured as {seconds}, which is not a real duration. \
                     Re-probe the file (or re-encode it) before publishing."
                ),
            ));
        }
        if let Some(cap) = envelope.max_duration_seconds {
            if seconds > f64::from(cap) {
                return Some(Refusal::new(
                    "facebook.video.too_long",
                    format!(
                        "The video is {seconds:.0}s; Facebook videos stop at {cap}s (4 hours)."
                    ),
                ));
            }
        }
    }

    if let (Some(bytes), Some(limit)) = (measurements.size_bytes, envelope.max_bytes) {
        if bytes > limit {
            return Some(Refusal::new(
                "facebook.video.too_large",
                format!(
                    "The video is {:.2} GB; Facebook accepts at most {:.2} GB.",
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
/// Python `_media_source` raises `FACEBOOK_MEDIA_NOT_FOUND: no such file: <path>`
/// before any request is made. The Rust crate refuses the same way, at
/// preflight, so a missing file never reaches the transport.
#[must_use]
pub fn media_missing_violation(source: &MediaSource) -> Option<Refusal> {
    let MediaSource::LocalFile(path) = source else {
        return None;
    };
    if path.exists() {
        return None;
    }
    Some(Refusal::new(
        "FACEBOOK_MEDIA_NOT_FOUND",
        format!("FACEBOOK_MEDIA_NOT_FOUND: no such file: {}", path.display()),
    ))
}

/// Whether a public URL is one Meta can fetch.
///
/// Meta downloads the media itself for `file_url`/`url`, so `http://`,
/// `localhost` and RFC 1918 addresses are requests it cannot complete — and an
/// SSRF probe into the operator's own network. The rule lives in
/// `xpst_provider::url` so Facebook, Threads and TikTok share it; the shared
/// refusal is translated into this crate's own [`Refusal`] so a surface sees one
/// vocabulary.
#[must_use]
pub fn public_url_violation(source: &MediaSource) -> Option<Refusal> {
    let MediaSource::PublicUrl(url) = source else {
        return None;
    };
    xpst_provider::url::validate_public_media_url(url)
        .err()
        .map(|refusal| Refusal::new("facebook.media.invalid_public_url", refusal.message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_caption_limit_is_the_python_constant() {
        assert_eq!(MAX_CAPTION_LENGTH, 63_206);
        assert_eq!(MAX_PAGE_LIST_REQUESTS, 10);
        assert_eq!(
            ME_ACCOUNTS_FIELDS,
            "id,name,category,tasks,link,access_token"
        );
        assert_eq!(
            PAGE_FIELDS,
            "id,name,category,link,username,followers_count"
        );
    }

    #[test]
    fn the_video_limits_are_the_shared_envelope_numbers() {
        let envelope = video_envelope(PLATFORM).expect("facebook has an envelope row");
        assert_eq!(envelope.max_duration_seconds, Some(14_400));
        assert_eq!(envelope.max_bytes, Some(10 * 1024 * 1024 * 1024));
        assert_eq!(MAX_VIDEO_DURATION_SECONDS, 14_400);
        assert_eq!(MAX_VIDEO_BYTES, 10 * 1024 * 1024 * 1024);
        assert_eq!(envelope.containers, &[".mp4", ".mov"]);
    }

    #[test]
    fn a_caption_at_the_limit_is_unchanged_and_one_over_is_cut() {
        let at_limit = "a".repeat(MAX_CAPTION_LENGTH);
        assert_eq!(truncate_caption(&at_limit), at_limit);
        let over = "a".repeat(MAX_CAPTION_LENGTH + 5);
        let cut = truncate_caption(&over);
        assert_eq!(cut.chars().count(), MAX_CAPTION_LENGTH);
        assert_eq!(cut, "a".repeat(MAX_CAPTION_LENGTH));
    }

    #[test]
    fn truncation_counts_characters_not_bytes() {
        // A multi-byte character at the boundary must not panic or split.
        let caption = "é".repeat(MAX_CAPTION_LENGTH + 1);
        let cut = truncate_caption(&caption);
        assert_eq!(cut.chars().count(), MAX_CAPTION_LENGTH);
        assert!(cut.chars().all(|character| character == 'é'));
    }

    #[test]
    fn a_video_at_the_ceiling_is_accepted_and_one_over_is_refused() {
        let at_cap = MediaMeasurements {
            duration_s: Some(14_400.0),
            size_bytes: Some(10 * 1024 * 1024 * 1024),
            width: None,
            height: None,
        };
        assert!(video_violation(None, &at_cap).is_none());

        let too_long = MediaMeasurements {
            duration_s: Some(14_400.5),
            ..at_cap
        };
        let refusal = video_violation(None, &too_long).expect("14,400.5 s is over the 4 h cap");
        assert_eq!(refusal.code, "facebook.video.too_long");

        let too_large = MediaMeasurements {
            size_bytes: Some(10 * 1024 * 1024 * 1024 + 1),
            ..at_cap
        };
        let refusal = video_violation(None, &too_large).expect("10 GiB + 1 byte is over the cap");
        assert_eq!(refusal.code, "facebook.video.too_large");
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
            assert_eq!(refusal.code, "facebook.video.invalid_duration");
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
            .expect("avi is not a Facebook container");
        assert_eq!(refusal.code, "facebook.video.unsupported_container");
        assert!(video_violation(Some(Path::new("/tmp/clip.mp4")), &measurements).is_none());
        assert!(video_violation(Some(Path::new("/tmp/clip.mov")), &measurements).is_none());
    }

    #[test]
    fn a_missing_local_file_is_refused_with_the_python_code() {
        let source = MediaSource::LocalFile(PathBuf::from("/nonexistent/xpst-facebook/clip.mp4"));
        let refusal = media_missing_violation(&source).expect("a missing file must be refused");
        assert_eq!(refusal.code, "FACEBOOK_MEDIA_NOT_FOUND");
        assert!(refusal
            .message
            .starts_with("FACEBOOK_MEDIA_NOT_FOUND: no such file:"));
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
}
