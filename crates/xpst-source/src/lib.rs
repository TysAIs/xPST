//! Content sources: local files and the yt-dlp subprocess adapter.
//!
//! Parity targets: `src/xpst/sources/{local,tiktok,youtube,x,instagram}.py` and
//! `src/xpst/services/source_service.py`, as reached by `xpst run`,
//! `xpst watch`, `xpst backfill` and `xpst schedule run`.
//!
//! **Why a child process and not an HTTP client.** Every network source in the
//! shipped engine is `yt-dlp`: the extractor, the cookie handling, the format
//! selection and the bot-detection behaviour all live in that binary, and the
//! engine shells out to it. Re-implementing any of them here would be a second
//! behaviour for the same fact, so this crate builds the same command line the
//! Python source builds and parses the same `--dump-json` lines. That also makes
//! the whole crate testable with no network at all: a scripted binary on
//! `XPST_YTDLP_PATH` is the source.
//!
//! **A source that cannot fetch is a failure, never a silent skip.** The shipped
//! `SourceService.fetch_new_videos` catches the exception, records it in
//! `health.sources.<name>` (issue #296: a dead source used to degrade nothing)
//! and returns an empty list — which is why `run` reports `no_new_videos` for a
//! source that never answered. [`SourceService::fetch`] keeps the two facts
//! apart: [`FetchOutcome::Failed`] carries the source's own sentence and the
//! caller reports it as a per-candidate failure, while [`FetchOutcome::Fetched`]
//! with an empty list is the honest "nothing new".
//!
//! **What is ported and what is not.** The local source is complete (listing,
//! grouping, copy). The yt-dlp sources are complete for listing and download;
//! the Instagram source's `instagrapi` client is not ported (it is a Python
//! library, not a CLI), so an Instagram fetch answers the shipped engine's own
//! "not configured" sentence when no username is set and a named
//! `SOURCE_NOT_PORTED` failure otherwise — never a silent empty list.
//!
//! **Two questions, two halves.** [`SourceService`] answers *what is new at this
//! profile?* (the listing half, used by `run`/`watch`). [`candidate::Source`]
//! answers *where is this one candidate's file?* (the candidate half, used by
//! `backfill`, `failures retry` and `schedule run`, which already hold a
//! platform and an id). The candidate half reaches the three remote platforms
//! through the [`candidate::Fetcher`] trait — [`ytdlp::YtDlpFetcher`] is the
//! shipped implementation and [`candidate::ScriptedFetcher`] is the in-memory
//! one CI uses — so no test in this crate can open a socket.

#![forbid(unsafe_code)]

pub mod candidate;
pub mod local;
pub mod service;
pub mod ytdlp;

pub use candidate::{
    mime_for, Candidate, FetchedMedia, Fetcher, Platform, ResolvedSource, ScriptedFetcher, Source,
    SourceError,
};
pub use local::LocalSource;
pub use service::{FetchOutcome, SourceService, VideoMetadata};
pub use ytdlp::{YtDlpFetcher, YtDlpSource, YtDlpSpec};

/// The source names the CLI accepts (`_SOURCE_CHOICES`).
pub const SOURCE_CHOICES: [&str; 6] = ["tiktok", "youtube", "x", "instagram", "local", "all"];

/// `xpst.content`'s media extension tuples, in the shipped order.
///
/// The local source scans these and the publish pipeline classifies by them; a
/// second list would let the two disagree about what a `.webp` is.
pub mod extensions {
    /// Video extensions (`VIDEO_EXTENSIONS`).
    pub const VIDEO: [&str; 8] = [
        ".mp4", ".mov", ".avi", ".mkv", ".webm", ".flv", ".wmv", ".m4v",
    ];
    /// Image extensions (`IMAGE_EXTENSIONS`).
    pub const IMAGE: [&str; 7] = [".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp", ".tiff"];
    /// Every media extension the local source scans (`ALL_MEDIA_EXTENSIONS`).
    pub const ALL: [&str; 15] = [
        ".mp4", ".mov", ".avi", ".mkv", ".webm", ".flv", ".wmv", ".m4v", ".jpg", ".jpeg", ".png",
        ".gif", ".webp", ".bmp", ".tiff",
    ];

    /// `media_kind(path)`: `"video"`, `"image"` or `"unknown"`.
    #[must_use]
    pub fn media_kind(path: &str) -> &'static str {
        let suffix = std::path::Path::new(path)
            .suffix_lower()
            .unwrap_or_default();
        if VIDEO.contains(&suffix.as_str()) {
            "video"
        } else if IMAGE.contains(&suffix.as_str()) {
            "image"
        } else {
            "unknown"
        }
    }

    /// `Path(path).suffix.lower()` — a small extension trait so the call site
    /// reads like the Python it ports.
    trait SuffixLower {
        fn suffix_lower(&self) -> Option<String>;
    }

    impl SuffixLower for std::path::Path {
        fn suffix_lower(&self) -> Option<String> {
            self.extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        }
    }
}
