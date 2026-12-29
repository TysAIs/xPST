//! What the caller has, versus what Threads will take.
//!
//! A media source is either a local file or a public URL, and *both* the
//! capability question ("can this path carry that source at all?") and the
//! measurement question ("is this file inside the platform's limits?") are
//! asked before any request is made.
//!
//! Threads is the one destination in this workspace that cannot take a local
//! file at all: the container takes a `video_url` and Meta fetches it from a
//! public server. [`MediaSource::LocalFile`] therefore exists so the refusal can
//! name the file the user gave, never so it can be uploaded.

use std::path::{Path, PathBuf};

use crate::error::Refusal;

/// The measurements a caller supplies about a piece of media.
///
/// Re-exported from `xpst_core::envelope` so the shared video envelope and this
/// crate's limits speak the same type. Every field is optional because this
/// crate never runs `ffprobe`: the caller measures, and a value it did not
/// measure is `None` rather than a guess. A limit whose measurement is absent is
/// not enforced — refusing on an invented number is worse than letting the
/// platform answer.
pub use xpst_core::envelope::MediaMeasurements;

/// Where the bytes for one item live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    /// A file on this machine. Threads cannot take it — the API has no upload
    /// endpoint — so this variant is always refused at preflight.
    LocalFile(PathBuf),
    /// An `http(s)` URL Meta fetches itself. The only way to publish media to
    /// Threads.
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
    /// fetching it is the platform's job, and pretending we had them would make
    /// the URL path look like an upload path. Threads never calls this for a
    /// publish; it exists so a caller that tries gets a typed refusal instead of
    /// an empty buffer.
    pub fn read_bytes(&self) -> Result<Vec<u8>, Refusal> {
        match self {
            Self::LocalFile(path) => std::fs::read(path).map_err(|error| {
                Refusal::new(
                    "threads.media.unreadable",
                    format!("Could not read {}: {error}", path.display()),
                )
            }),
            Self::PublicUrl(url) => Err(Refusal::new(
                "threads.media.not_local",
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
        assert_eq!(refusal.code, "threads.media.not_local");

        let path =
            std::env::temp_dir().join(format!("xpst-threads-media-{}.bin", std::process::id()));
        std::fs::write(&path, b"abc").expect("write temp file");
        let local = MediaSource::LocalFile(path.clone());
        assert_eq!(local.read_bytes().expect("readable"), b"abc");
        std::fs::remove_file(path).ok();
    }
}
