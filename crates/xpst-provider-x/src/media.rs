//! Media bytes, X's per-kind caps, and the 5 MiB segmentation its chunked upload
//! expects.
//!
//! X's v2 upload takes a file as `initialize` (total bytes and a
//! `media_category`), followed by `append` segments of at most 5 MiB, then
//! `finalize`. The segment size is the vendor's, not a tuning knob — this module
//! exists so the client never has a second opinion about it, and so a 300 MB
//! video is never held in memory at once.
//!
//! # What the first version got wrong (`H-10`, `H-11`, `L-04`)
//!
//! * **No `media_category`.** X's v2 `initialize` requires one, and without it
//!   the upload is treated as an image — so a video was rejected at `finalize`
//!   after every byte was spent. [`MediaCategory`] is derived from the MIME type
//!   and sent on `initialize`.
//! * **No per-kind caps.** An image is 5 MiB, a GIF 15 MiB, a video 512 MiB and
//!   140 s. One shared cap let a 20 MiB PNG through to a late rejection.
//! * **`.gif` was `application/octet-stream`.** X needs `image/gif` to treat it
//!   as an animated GIF rather than a broken image.
//! * **The file was reopened per segment.** A file replaced mid-upload was read
//!   from two different versions, and a file truncated between segments produced
//!   a 0-byte `APPEND` that the endpoint accepted and silently ignored — an
//!   infinite loop. [`MediaReader`] opens once, sizes the open descriptor, and
//!   refuses a short read.
//! * **`total as usize` truncated on 32-bit targets.** All offset arithmetic is
//!   `u64` now.
//!
//! No path or filename is hashed into anything public: the media identity used
//! for duplicate detection is supplied by the caller (see [`crate::duplicate`]),
//! not inferred from where the file happens to live.

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::XError;

/// The segment size X documents for chunked video upload (5 MiB).
pub const MEDIA_CHUNK_BYTES: usize = 5 * 1024 * 1024;

/// Largest still image X accepts (5 MiB).
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// Largest animated GIF X accepts (15 MiB).
pub const MAX_GIF_BYTES: u64 = 15 * 1024 * 1024;

/// Largest video X accepts (512 MiB).
pub const MAX_VIDEO_BYTES: u64 = 512 * 1024 * 1024;

/// Longest video X accepts for a standard account (140 s).
///
/// Premium accounts allow longer; the caller raises it with
/// `x.max_video_duration_seconds`, which is why the check takes the limit as a
/// parameter rather than reading this constant directly.
pub const MAX_VIDEO_DURATION_SECONDS: u32 = 140;

/// Most images one tweet may carry.
pub const MAX_IMAGES_PER_TWEET: usize = 4;

/// What X calls the media on `initialize`.
///
/// The category is not cosmetic: it decides how X processes the upload, and a
/// video sent without `tweet_video` is treated as an image and rejected at
/// `finalize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCategory {
    /// `tweet_image` — a still JPEG/PNG/WEBP, at most 5 MiB.
    TweetImage,
    /// `tweet_gif` — an animated GIF, at most 15 MiB.
    TweetGif,
    /// `tweet_video` — an MP4/MOV, at most 512 MiB and 140 s.
    TweetVideo,
}

impl MediaCategory {
    /// The wire spelling X expects on `initialize`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TweetImage => "tweet_image",
            Self::TweetGif => "tweet_gif",
            Self::TweetVideo => "tweet_video",
        }
    }

    /// The category for a MIME type, or `None` when X cannot take it.
    #[must_use]
    pub fn from_mime(mime: &str) -> Option<Self> {
        match mime.trim().to_ascii_lowercase().as_str() {
            "image/jpeg" | "image/png" | "image/webp" => Some(Self::TweetImage),
            "image/gif" => Some(Self::TweetGif),
            "video/mp4" | "video/quicktime" => Some(Self::TweetVideo),
            _ => None,
        }
    }

    /// The largest file this category accepts.
    #[must_use]
    pub const fn max_bytes(self) -> u64 {
        match self {
            Self::TweetImage => MAX_IMAGE_BYTES,
            Self::TweetGif => MAX_GIF_BYTES,
            Self::TweetVideo => MAX_VIDEO_BYTES,
        }
    }

    /// Whether this category is a video (the only one with a duration cap).
    #[must_use]
    pub const fn is_video(self) -> bool {
        matches!(self, Self::TweetVideo)
    }

    /// The word a refusal uses.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TweetImage => "image",
            Self::TweetGif => "GIF",
            Self::TweetVideo => "video",
        }
    }
}

/// Where the bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    /// In-memory bytes, used by probes and tests.
    Bytes(Vec<u8>),
    /// A file read one segment at a time; never loaded whole.
    File(PathBuf),
}

/// A media attachment: bytes plus the MIME type X is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub source: MediaSource,
    pub media_type: String,
}

impl Media {
    #[must_use]
    pub fn new(source: MediaSource, media_type: impl Into<String>) -> Self {
        Self {
            source,
            media_type: media_type.into(),
        }
    }

    /// Video held in memory; the MIME type X expects for MP4.
    #[must_use]
    pub fn video_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self::new(MediaSource::Bytes(bytes.into()), "video/mp4")
    }

    /// A file on disk, with the MIME type inferred from its extension.
    ///
    /// The file is not opened here, so constructing a request cannot fail; a
    /// missing file becomes [`XError::MediaIo`] at upload time.
    #[must_use]
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let media_type = media_type_for(&path).to_string();
        Self::new(MediaSource::File(path), media_type)
    }

    #[must_use]
    pub fn bytes_len(&self) -> Option<u64> {
        match &self.source {
            MediaSource::Bytes(bytes) => Some(bytes.len() as u64),
            MediaSource::File(_) => None,
        }
    }

    /// The category X will process this as, or `None` when it cannot take it.
    #[must_use]
    pub fn category(&self) -> Option<MediaCategory> {
        MediaCategory::from_mime(&self.media_type)
    }

    /// Total size of the media, read from disk for file sources.
    pub fn total_bytes(&self) -> Result<u64, XError> {
        match &self.source {
            MediaSource::Bytes(bytes) => Ok(bytes.len() as u64),
            MediaSource::File(path) => {
                std::fs::metadata(path)
                    .map(|meta| meta.len())
                    .map_err(|error| XError::MediaIo {
                        detail: format!("{}: {error}", path.display()),
                    })
            }
        }
    }

    /// Number of `append` segments this media needs, in `u64`.
    pub fn segment_count(&self) -> Result<u64, XError> {
        let total = self.total_bytes()?;
        if total == 0 {
            return Ok(0);
        }
        Ok(total.div_ceil(MEDIA_CHUNK_BYTES as u64))
    }

    /// Read one segment, in order. `index` is the `segment_index` X receives.
    ///
    /// Kept for callers that hold bytes or want a one-shot read; the upload path
    /// uses [`MediaReader`], which holds the descriptor open across segments.
    pub fn read_segment(&self, index: u64) -> Result<Vec<u8>, XError> {
        let offset =
            index
                .checked_mul(MEDIA_CHUNK_BYTES as u64)
                .ok_or_else(|| XError::MediaIo {
                    detail: format!("segment index {index} overflows the offset"),
                })?;
        match &self.source {
            MediaSource::Bytes(bytes) => {
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                if start >= bytes.len() {
                    return Ok(Vec::new());
                }
                let end = (start + MEDIA_CHUNK_BYTES).min(bytes.len());
                Ok(bytes[start..end].to_vec())
            }
            MediaSource::File(path) => {
                let mut file = File::open(path).map_err(|error| XError::MediaIo {
                    detail: format!("{}: {error}", path.display()),
                })?;
                file.seek(SeekFrom::Start(offset))
                    .map_err(|error| XError::MediaIo {
                        detail: format!("{}: {error}", path.display()),
                    })?;
                let mut buffer = Vec::with_capacity(MEDIA_CHUNK_BYTES);
                file.take(MEDIA_CHUNK_BYTES as u64)
                    .read_to_end(&mut buffer)
                    .map_err(|error| XError::MediaIo {
                        detail: format!("{}: {error}", path.display()),
                    })?;
                Ok(buffer)
            }
        }
    }

    /// Filename reported in the multipart segment. Deliberately generic: the
    /// user's filename is not part of the protocol and need not be exposed.
    #[must_use]
    pub fn upload_name(&self) -> &'static str {
        if self.media_type.starts_with("video/") {
            "media.mp4"
        } else if self.media_type == "image/png" {
            "media.png"
        } else if self.media_type == "image/webp" {
            "media.webp"
        } else if self.media_type == "image/gif" {
            "media.gif"
        } else if self.media_type.starts_with("image/") {
            "media.jpg"
        } else {
            "media.bin"
        }
    }
}

impl fmt::Display for Media {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let size = self
            .bytes_len()
            .map_or_else(|| "file".to_string(), |len| format!("{len} bytes"));
        write!(f, "{} ({size})", self.media_type)
    }
}

/// A media source opened once, for the whole upload (`H-11`).
///
/// The descriptor is held open across every segment, and the total size comes
/// from the *open* descriptor rather than a second `metadata()` call on the path
/// — so a file replaced or deleted mid-upload cannot make the two disagree, and
/// a file truncated between segments is a clean error instead of a 0-byte
/// `APPEND`.
pub struct MediaReader {
    source: ReaderSource,
    total_bytes: u64,
}

enum ReaderSource {
    Bytes { bytes: Vec<u8> },
    File(File),
}

impl MediaReader {
    /// Open a media source for streaming.
    pub fn open(media: &Media) -> Result<Self, XError> {
        match &media.source {
            MediaSource::Bytes(bytes) => Ok(Self {
                total_bytes: bytes.len() as u64,
                source: ReaderSource::Bytes {
                    bytes: bytes.clone(),
                },
            }),
            MediaSource::File(path) => {
                let file = File::open(path).map_err(|error| XError::MediaIo {
                    detail: format!("{}: {error}", path.display()),
                })?;
                // Size the OPEN descriptor: a path-based `metadata()` is a
                // second lookup that can see a different file.
                let total_bytes =
                    file.metadata()
                        .map(|meta| meta.len())
                        .map_err(|error| XError::MediaIo {
                            detail: format!("{}: {error}", path.display()),
                        })?;
                Ok(Self {
                    source: ReaderSource::File(file),
                    total_bytes,
                })
            }
        }
    }

    /// The size the upload was sized from.
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// How many `append` segments this media needs.
    #[must_use]
    pub const fn segment_count(&self) -> u64 {
        if self.total_bytes == 0 {
            return 0;
        }
        self.total_bytes.div_ceil(MEDIA_CHUNK_BYTES as u64)
    }

    /// Read segment `index`, refusing a short read.
    ///
    /// A short read is a failure, never a smaller chunk: a 0-byte `APPEND` is
    /// accepted by the endpoint and silently advances nothing, which turns a
    /// truncated file into an infinite loop (`L-04`).
    pub fn read_segment(&mut self, index: u64) -> Result<Vec<u8>, XError> {
        let offset =
            index
                .checked_mul(MEDIA_CHUNK_BYTES as u64)
                .ok_or_else(|| XError::MediaIo {
                    detail: format!("segment index {index} overflows the offset"),
                })?;
        if offset >= self.total_bytes {
            return Err(XError::MediaIo {
                detail: format!(
                    "segment {index} starts at {offset}, past the file's {} bytes",
                    self.total_bytes
                ),
            });
        }
        let expected = (self.total_bytes - offset).min(MEDIA_CHUNK_BYTES as u64);
        let expected_len = usize::try_from(expected).unwrap_or(usize::MAX);

        match &mut self.source {
            ReaderSource::Bytes { bytes } => {
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                let end = (start + expected_len).min(bytes.len());
                let slice = bytes[start..end].to_vec();
                if slice.len() != expected_len {
                    return Err(XError::MediaIo {
                        detail: format!(
                            "segment {index} read {} of {expected_len} bytes at offset {offset}",
                            slice.len()
                        ),
                    });
                }
                Ok(slice)
            }
            ReaderSource::File(file) => {
                file.seek(SeekFrom::Start(offset))
                    .map_err(|error| XError::MediaIo {
                        detail: format!("could not seek to {offset}: {error}"),
                    })?;
                let mut buffer = vec![0u8; expected_len];
                let mut filled = 0usize;
                while filled < expected_len {
                    match file.read(&mut buffer[filled..]) {
                        Ok(0) => {
                            return Err(XError::MediaIo {
                                detail: format!(
                                    "the file ended after {filled} of {expected_len} bytes at \
                                     offset {offset}; it was truncated during the upload"
                                ),
                            })
                        }
                        // `EINTR` is a signal, not a failure: retry the read.
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => {
                            return Err(XError::MediaIo {
                                detail: format!("could not read at {offset}: {error}"),
                            })
                        }
                        Ok(read) => filled += read,
                    }
                }
                Ok(buffer)
            }
        }
    }
}

impl fmt::Debug for MediaReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaReader")
            .field("total_bytes", &self.total_bytes)
            .field(
                "source",
                &match self.source {
                    ReaderSource::Bytes { .. } => "bytes",
                    ReaderSource::File(_) => "file",
                },
            )
            .finish()
    }
}

/// The MIME type for a path, by extension.
///
/// `.gif` maps to `image/gif` (`H-10`): `application/octet-stream` made X treat
/// an animated GIF as a broken image.
#[must_use]
pub fn media_type_for(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str, bytes: &[u8]) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("xpst-x-media-{}-{tag}.bin", std::process::id()));
        std::fs::write(&path, bytes).expect("write temp media");
        path
    }

    #[test]
    fn a_gif_is_an_animated_gif_not_an_octet_stream() {
        assert_eq!(media_type_for(Path::new("a.gif")), "image/gif");
        assert_eq!(media_type_for(Path::new("a.GIF")), "image/gif");
        assert_eq!(
            Media::from_path("/tmp/a.gif").category(),
            Some(MediaCategory::TweetGif)
        );
        assert_eq!(Media::from_path("/tmp/a.gif").upload_name(), "media.gif");
    }

    #[test]
    fn a_category_is_derived_from_the_mime_type() {
        assert_eq!(
            MediaCategory::from_mime("image/jpeg"),
            Some(MediaCategory::TweetImage)
        );
        assert_eq!(
            MediaCategory::from_mime("image/png"),
            Some(MediaCategory::TweetImage)
        );
        assert_eq!(
            MediaCategory::from_mime("image/webp"),
            Some(MediaCategory::TweetImage)
        );
        assert_eq!(
            MediaCategory::from_mime("image/gif"),
            Some(MediaCategory::TweetGif)
        );
        assert_eq!(
            MediaCategory::from_mime("video/mp4"),
            Some(MediaCategory::TweetVideo)
        );
        assert_eq!(
            MediaCategory::from_mime("video/quicktime"),
            Some(MediaCategory::TweetVideo)
        );
        assert_eq!(MediaCategory::from_mime("application/pdf"), None);
        assert_eq!(
            MediaCategory::from_mime("IMAGE/JPEG"),
            Some(MediaCategory::TweetImage)
        );
    }

    #[test]
    fn the_per_kind_caps_are_the_documented_ones() {
        assert_eq!(MediaCategory::TweetImage.max_bytes(), 5 * 1024 * 1024);
        assert_eq!(MediaCategory::TweetGif.max_bytes(), 15 * 1024 * 1024);
        assert_eq!(MediaCategory::TweetVideo.max_bytes(), 512 * 1024 * 1024);
        assert!(MediaCategory::TweetVideo.is_video());
        assert!(!MediaCategory::TweetGif.is_video());
    }

    #[test]
    fn a_reader_sizes_the_open_descriptor_and_reads_in_order() {
        let path = temp_file("ordered", &[0xABu8; 12]);
        let media = Media::from_path(&path);
        let mut reader = MediaReader::open(&media).expect("open");
        assert_eq!(reader.total_bytes(), 12);
        assert_eq!(reader.segment_count(), 1);
        let segment = reader.read_segment(0).expect("read");
        assert_eq!(segment.len(), 12);
        std::fs::remove_file(path).ok();
    }

    /// `H-11`/`L-04`: a file truncated after the reader was opened is a clean
    /// error, never a short or empty segment.
    #[test]
    fn a_truncated_file_is_a_clean_error_not_a_short_segment() {
        let path = temp_file("truncated", &[0xCDu8; 12]);
        let media = Media::from_path(&path);
        let mut reader = MediaReader::open(&media).expect("open");
        // Shrink the file underneath the held descriptor.
        std::fs::write(&path, vec![0xCDu8; 4]).expect("truncate");
        let error = reader
            .read_segment(0)
            .expect_err("a truncated file must not yield a short segment");
        assert!(
            error.to_string().contains("truncated") || error.to_string().contains("ended after"),
            "{error}"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn a_segment_past_the_end_is_refused() {
        let path = temp_file("past-end", &[0x11u8; 4]);
        let media = Media::from_path(&path);
        let mut reader = MediaReader::open(&media).expect("open");
        let error = reader.read_segment(1).expect_err("past the end");
        assert!(error.to_string().contains("past the file"), "{error}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn a_zero_byte_file_has_no_segments() {
        let path = temp_file("empty", b"");
        let media = Media::from_path(&path);
        let reader = MediaReader::open(&media).expect("open");
        assert_eq!(reader.total_bytes(), 0);
        assert_eq!(reader.segment_count(), 0);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn the_segment_count_is_u64_math() {
        let media = Media::new(
            MediaSource::Bytes(vec![0u8; MEDIA_CHUNK_BYTES * 2 + 1]),
            "video/mp4",
        );
        assert_eq!(media.segment_count().expect("count"), 3);
    }
}
