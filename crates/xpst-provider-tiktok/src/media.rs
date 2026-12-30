//! What the caller has, versus what TikTok will take.
//!
//! TikTok's Content Posting API offers two media transports: `FILE_UPLOAD`
//! (the client `PUT`s the bytes to a URL TikTok returns) and `PULL_FROM_URL`
//! (TikTok downloads from a URL the developer has verified ownership of). The
//! Python reference (`src/xpst/platforms/tiktok.py`) implements `FILE_UPLOAD`
//! only, and so does this crate: a public URL is refused at preflight with
//! `tiktok.media.needs_local_file`, because `PULL_FROM_URL` needs a verified
//! domain this crate cannot check.

use std::path::{Path, PathBuf};

use crate::error::Refusal;

/// Where the bytes for one item live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    /// A file on this machine. The only transport this crate implements: the
    /// bytes are streamed to the `upload_url` the init call returns.
    LocalFile(PathBuf),
    /// An `http(s)` URL. Refused at preflight: `PULL_FROM_URL` requires a
    /// domain verified in the TikTok developer portal, which this crate cannot
    /// check, and the Python reference does not implement it either.
    PublicUrl(String),
}

impl MediaSource {
    /// The URL, when this source is one.
    #[must_use]
    pub fn public_url(&self) -> Option<&str> {
        match self {
            Self::PublicUrl(url) => Some(url.as_str()),
            Self::LocalFile(_) => None,
        }
    }

    /// The local path, when this source is one.
    #[must_use]
    pub fn local_path(&self) -> Option<&Path> {
        match self {
            Self::LocalFile(path) => Some(path.as_path()),
            Self::PublicUrl(_) => None,
        }
    }

    /// A label that is safe to put in a message: the file name or the host of
    /// the URL.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::LocalFile(path) => path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            ),
            Self::PublicUrl(url) => host_of(url).unwrap_or_else(|| url.clone()),
        }
    }

    /// The bytes this source stands for.
    ///
    /// Only meaningful for a local file; a URL has no bytes here by design —
    /// fetching it is not this crate's job, and pretending we had them would
    /// make the URL path look like an upload path.
    pub fn read_bytes(&self) -> Result<Vec<u8>, Refusal> {
        match self {
            Self::LocalFile(path) => std::fs::read(path).map_err(|error| {
                Refusal::new(
                    "tiktok.media.unreadable",
                    format!("Could not read {}: {error}", path.display()),
                )
            }),
            Self::PublicUrl(url) => Err(Refusal::new(
                "tiktok.media.not_local",
                format!("{url} is a URL, so there are no local bytes to upload."),
            )),
        }
    }
}

fn host_of(url: &str) -> Option<String> {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    without_scheme
        .split('/')
        .next()
        .filter(|host| !host.is_empty())
        .map(ToString::to_string)
}

/// The measurements a caller supplies about a piece of media.
///
/// Re-exported from `xpst_core::envelope` so the shared video envelope and this
/// crate's limits speak the same type. Every field is optional because this
/// crate never runs `ffprobe`: the caller measures, and a value it did not
/// measure is `None` rather than a guess. A limit whose measurement is absent is
/// not enforced — refusing on an invented number is worse than letting the
/// platform answer.
pub use xpst_core::envelope::MediaMeasurements;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_never_leaks_a_full_path() {
        let source = MediaSource::LocalFile(PathBuf::from("/home/someone/videos/clip.mp4"));
        assert_eq!(source.describe(), "clip.mp4");
        let url = MediaSource::PublicUrl("https://cdn.example.com/a/b/c.mp4".to_string());
        assert_eq!(url.describe(), "cdn.example.com");
    }

    #[test]
    fn a_url_has_no_local_bytes_and_a_local_file_does() {
        let url = MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string());
        let refusal = url.read_bytes().expect_err("a URL has no bytes");
        assert_eq!(refusal.code, "tiktok.media.not_local");

        let path =
            std::env::temp_dir().join(format!("xpst-tiktok-media-{}.bin", std::process::id()));
        std::fs::write(&path, b"abc").expect("write temp file");
        let local = MediaSource::LocalFile(path.clone());
        assert_eq!(local.read_bytes().expect("readable"), b"abc");
        std::fs::remove_file(path).ok();
    }
}
