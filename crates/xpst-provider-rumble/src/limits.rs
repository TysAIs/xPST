//! Rumble's documented limits, enforced conservatively.
//!
//! Every number here is read from, or pinned against, a source that already
//! exists in this workspace — the Python reference uploader
//! (`src/xpst/platforms/rumble.py`), the shared video envelope
//! (`xpst_core::envelope`), the content contract (`xpst_core::content`) and the
//! capability matrix (`docs/PLATFORM-CAPABILITY-MATRIX.md`). Nothing is
//! invented, and each constant carries its source next to it.
//!
//! | limit | value | source |
//! |---|---|---|
//! | video containers | `.mp4`, `.mov` | `xpst_core::envelope` (`rumble`), Python `VideoEnvelope` |
//! | video codec | h264 | `xpst_core::envelope` (`rumble`) |
//! | video duration | **none** | `xpst_core::envelope` (`rumble`): `max_duration_seconds: None` |
//! | video size | **none** | `xpst_core::envelope` (`rumble`): `max_bytes: None` |
//! | modes | long-form only | `xpst_core::envelope` (`rumble`): `modes: [Long]` |
//! | title | 100 characters (truncated) | Python `RumbleUploader._split_caption`: `lines[0].strip()[:100]` |
//! | default title | `New video` | Python `RumbleUploader._split_caption` |
//! | caption | **none declared** | `xpst_core::content::text_limit("rumble")` is `None` |
//!
//! # No duration or size ceiling, on purpose
//!
//! Rumble's upload limits are per-plan and the API is partner-gated, so the
//! registry stores `None` rather than an invented number. A measured duration
//! or size is therefore never refused here; the platform answers for itself.
//! The one thing that *is* refused is a container outside `.mp4`/`.mov`, which
//! the shared envelope declares.
//!
//! # Title truncation is the Python behaviour, not a refusal
//!
//! `_split_caption` cuts the first line to 100 characters (`[:100]`) and never
//! refuses a long caption. [`split_caption`] is the one place that cut happens.

use std::path::Path;

use xpst_core::content::text_limit;
use xpst_core::envelope::video_envelope;

use crate::error::Refusal;
use crate::media::{MediaMeasurements, MediaSource};

/// The platform key used by the shared capability tables.
pub const PLATFORM: &str = "rumble";

/// The longest title Rumble's partner upload accepts, in characters.
///
/// Python `RumbleUploader._split_caption` sends `lines[0].strip()[:100]`; the
/// title is a truncated prefix of the caption's first line, never a refusal.
pub const TITLE_MAX_CHARS: usize = 100;

/// The title used when the caption's first line is empty.
///
/// Python `RumbleUploader._split_caption`: `(lines[0] or "New video")`.
pub const DEFAULT_TITLE: &str = "New video";

/// The caption ceiling, when the shared table declares one.
///
/// `xpst_core::content::text_limit("rumble")` is `None`: the Python
/// `TEXT_LIMITS` table has no `rumble` row, so no caption length is refused.
/// The function is kept so a future table row is picked up without a code
/// change.
#[must_use]
pub fn max_caption_chars() -> Option<usize> {
    text_limit(PLATFORM)
}

/// The video containers Rumble accepts, from the shared envelope.
///
/// `xpst_core::envelope::video_envelope("rumble").containers` — `.mp4`, `.mov`.
#[must_use]
pub fn containers() -> &'static [&'static str] {
    video_envelope(PLATFORM).map_or(&[], |envelope| envelope.containers)
}

/// The longest video Rumble accepts, when the shared envelope declares one.
///
/// `None`: Rumble's limits are per-plan and the API is partner-gated, so the
/// registry stores `None` rather than an invented number.
#[must_use]
pub fn max_duration_seconds() -> Option<u32> {
    video_envelope(PLATFORM).and_then(|envelope| envelope.max_duration_seconds)
}

/// The largest video Rumble accepts, when the shared envelope declares one.
///
/// `None` for the same reason as [`max_duration_seconds`].
#[must_use]
pub fn max_bytes() -> Option<u64> {
    video_envelope(PLATFORM).and_then(|envelope| envelope.max_bytes)
}

/// Split a caption into `(title, description)` exactly as the Python reference
/// does.
///
/// `RumbleUploader._split_caption`:
///
/// ```python
/// lines = (caption or "").split("\n", 1)
/// title = (lines[0] or "New video").strip()[:100]
/// description = lines[1] if len(lines) > 1 else (caption or "")
/// ```
///
/// Three consequences that a hand-written split gets wrong:
///
/// * the description is the **whole caption** when there is no newline, not an
///   empty string;
/// * a first line of only whitespace is truthy in Python, so `"   \nbody"`
///   yields an **empty** title, not `New video` — only an empty first line
///   falls back to the default;
/// * the 100-character cut is taken after the strip, and counts characters
///   (Unicode scalar values), not bytes.
#[must_use]
pub fn split_caption(caption: &str) -> (String, String) {
    let (first, rest) = match caption.split_once('\n') {
        Some((first, rest)) => (first, Some(rest)),
        None => (caption, None),
    };
    let title_source = if first.is_empty() {
        DEFAULT_TITLE
    } else {
        first
    };
    let title: String = title_source.trim().chars().take(TITLE_MAX_CHARS).collect();
    let description = match rest {
        Some(rest) => rest.to_string(),
        None => caption.to_string(),
    };
    (title, description)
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
        "RUMBLE_MEDIA_NOT_FOUND",
        format!("RUMBLE_MEDIA_NOT_FOUND: no such file: {}", path.display()),
    ))
}

/// Whether a media source is a public URL, which this crate cannot upload.
///
/// The partner endpoint takes the bytes as a multipart part; there is no
/// URL-fetch path in the contract xPST relies on, and the Python reference has
/// none either.
#[must_use]
pub fn public_url_violation(source: &MediaSource) -> Option<Refusal> {
    let MediaSource::PublicUrl(url) = source else {
        return None;
    };
    Some(Refusal::new(
        "rumble.media.needs_local_file",
        format!(
            "Rumble cannot take a video from a URL ({url}): the partner upload takes the \
             rendition's bytes as a multipart part, so download the file first and publish the \
             local path."
        ),
    ))
}

/// Whether a video violates Rumble's envelope.
///
/// The numbers come from the shared registry (`xpst_core::envelope`), which is
/// itself ported from `src/xpst/content.py`: MP4/MOV, H.264, long-form only,
/// and **no** duration or size ceiling. A non-finite or non-positive duration
/// is a measured-and-impossible value and is refused rather than treated as
/// "fits" (`NaN > cap` is false).
#[must_use]
pub fn video_violation(path: Option<&Path>, measurements: &MediaMeasurements) -> Option<Refusal> {
    let envelope = video_envelope(PLATFORM)?;

    if measurements.size_bytes == Some(0) {
        return Some(Refusal::new(
            "RUMBLE_MEDIA_EMPTY",
            "RUMBLE_MEDIA_EMPTY: the video file is empty; there is nothing to upload.",
        ));
    }

    if let Some(path) = path {
        if let Some(suffix) = path.extension() {
            let dotted = format!(".{}", suffix.to_string_lossy().to_ascii_lowercase());
            if !envelope.containers.iter().any(|allowed| *allowed == dotted) {
                return Some(Refusal::new(
                    "rumble.video.unsupported_container",
                    format!(
                        "Rumble videos must be {}; this file is {dotted}.",
                        envelope.containers.join(" or ")
                    ),
                ));
            }
        }
    }

    if let Some(seconds) = measurements.duration_s {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Some(Refusal::new(
                "rumble.video.invalid_duration",
                format!(
                    "The video's duration measured as {seconds}, which is not a real duration. \
                     Re-probe the file (or re-encode it) before publishing."
                ),
            ));
        }
        if let Some(cap) = envelope.max_duration_seconds {
            if seconds > f64::from(cap) {
                return Some(Refusal::new(
                    "rumble.video.too_long",
                    format!("The video is {seconds:.0}s; Rumble videos stop at {cap}s."),
                ));
            }
        }
    }

    if let (Some(bytes), Some(limit)) = (measurements.size_bytes, envelope.max_bytes) {
        if bytes > limit {
            return Some(Refusal::new(
                "rumble.video.too_large",
                format!(
                    "The video is {:.2} GB; Rumble accepts at most {:.2} GB.",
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
    fn the_shared_envelope_declares_no_ceiling_and_long_form_only() {
        assert_eq!(max_caption_chars(), None);
        assert_eq!(containers(), &[".mp4", ".mov"]);
        assert_eq!(max_duration_seconds(), None);
        assert_eq!(max_bytes(), None);
        let envelope = video_envelope(PLATFORM).expect("the shared envelope has a rumble row");
        assert!(envelope.long_form);
        assert_eq!(envelope.modes, &[xpst_core::envelope::VideoMode::Long]);
    }

    #[test]
    fn a_seven_hour_video_is_not_refused_on_duration() {
        let measurements = MediaMeasurements {
            duration_s: Some(7.0 * 3600.0),
            size_bytes: Some(50 * 1024 * 1024 * 1024),
            ..MediaMeasurements::default()
        };
        assert!(video_violation(Some(Path::new("/tmp/episode.mp4")), &measurements).is_none());
    }

    #[test]
    fn a_container_outside_mp4_mov_is_refused() {
        let refusal = video_violation(
            Some(Path::new("/tmp/episode.avi")),
            &MediaMeasurements::default(),
        )
        .expect("avi is refused");
        assert_eq!(refusal.code, "rumble.video.unsupported_container");
        assert!(
            refusal.message.contains(".mp4 or .mov"),
            "{}",
            refusal.message
        );
    }

    #[test]
    fn an_empty_file_is_refused() {
        let refusal = video_violation(
            Some(Path::new("/tmp/episode.mp4")),
            &MediaMeasurements {
                size_bytes: Some(0),
                ..MediaMeasurements::default()
            },
        )
        .expect("empty is refused");
        assert_eq!(refusal.code, "RUMBLE_MEDIA_EMPTY");
    }

    #[test]
    fn a_nan_or_non_positive_duration_is_refused() {
        for seconds in [f64::NAN, 0.0, -1.0, f64::INFINITY] {
            let refusal = video_violation(
                Some(Path::new("/tmp/episode.mp4")),
                &MediaMeasurements {
                    duration_s: Some(seconds),
                    ..MediaMeasurements::default()
                },
            )
            .unwrap_or_else(|| panic!("{seconds} must be refused"));
            assert_eq!(refusal.code, "rumble.video.invalid_duration");
        }
    }

    #[test]
    fn a_missing_file_and_a_url_are_refused_before_any_request() {
        let missing = MediaSource::LocalFile(PathBuf::from("/nonexistent/xpst-rumble/clip.mp4"));
        let refusal = media_missing_violation(&missing).expect("missing file");
        assert_eq!(refusal.code, "RUMBLE_MEDIA_NOT_FOUND");
        assert!(refusal
            .message
            .starts_with("RUMBLE_MEDIA_NOT_FOUND: no such file:"));

        let url = MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string());
        let refusal = public_url_violation(&url).expect("a URL is refused");
        assert_eq!(refusal.code, "rumble.media.needs_local_file");
        assert!(refusal.message.contains("multipart part"));
    }

    #[test]
    fn the_caption_split_matches_the_python_reference() {
        assert_eq!(split_caption(""), ("New video".to_string(), String::new()));
        assert_eq!(
            split_caption("\n"),
            ("New video".to_string(), String::new())
        );
        assert_eq!(
            split_caption("Title\nbody"),
            ("Title".to_string(), "body".to_string())
        );
        assert_eq!(
            split_caption("Title"),
            ("Title".to_string(), "Title".to_string())
        );
        assert_eq!(
            split_caption("  spaced  \nbody"),
            ("spaced".to_string(), "body".to_string())
        );
        // A whitespace-only first line is truthy in Python, so the title is
        // empty rather than the default.
        assert_eq!(
            split_caption("   \nbody"),
            (String::new(), "body".to_string())
        );
        assert_eq!(
            split_caption("a\nb\nc"),
            ("a".to_string(), "b\nc".to_string())
        );
        assert_eq!(
            split_caption("\nbody only"),
            ("New video".to_string(), "body only".to_string())
        );
        assert_eq!(
            split_caption("Title\n"),
            ("Title".to_string(), String::new())
        );
        assert_eq!(
            split_caption("Title\n\nmore"),
            ("Title".to_string(), "\nmore".to_string())
        );
        let long = "x".repeat(150);
        let (title, description) = split_caption(&long);
        assert_eq!(title.chars().count(), 100);
        assert_eq!(description, long);
        let accented = "é".repeat(120);
        let (title, _) = split_caption(&accented);
        assert_eq!(title.chars().count(), 100);
    }
}
