//! One candidate → one local file plus the metadata the publish path needs.
//!
//! This is the *candidate* half of the source crate: the batch commands
//! (`run`, `watch`, `schedule run`, `backfill`, `failures retry`) do not ask
//! "what is new at this profile?" — they already hold a candidate (a platform
//! and a video id or URL, or an explicit local path) and need the file that
//! candidate names. [`SourceService`](crate::service::SourceService) answers the
//! listing question; [`Source`] answers this one.
//!
//! **The remote half is a [`Fetcher`], not a network client.** TikTok,
//! Instagram and YouTube are reached through the trait, so the crate never
//! opens a socket of its own: the shipped implementation is
//! [`YtDlpFetcher`](crate::ytdlp::YtDlpFetcher) (the same `yt-dlp` child process
//! the listing half runs) and a test drives the whole path with
//! [`ScriptedFetcher`], which is in-memory and touches nothing. That is what
//! makes "no live network call in CI, ever" a property of the type system
//! rather than a promise.
//!
//! **A candidate that cannot be fetched is a typed failure, never a skip.**
//! [`Source::resolve`] returns `Result<ResolvedSource, SourceError>`; the error
//! carries the candidate's own platform and id, so a batch caller reports it
//! against that candidate and continues with the rest. Nothing here panics on a
//! bad candidate, and nothing here returns an empty success.
//!
//! **What this module does NOT do.** It does not publish, does not plan a route
//! and does not write `state.json`. `crates/xpst-publish` remains the only
//! publish path; this module's whole output is a local file path plus metadata.

use std::path::{Path, PathBuf};

use crate::extensions::{self, ALL};
use crate::service::VideoMetadata;

/// The platform a candidate comes from.
///
/// The four the design's §1.2 rows name. `X` is deliberately absent: the
/// shipped engine has an X *listing* source but no X candidate fetch, and
/// inventing one here would be a second behaviour for a fact nobody asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Platform {
    /// `tiktok`.
    TikTok,
    /// `instagram`.
    Instagram,
    /// `youtube`.
    YouTube,
    /// A file or directory on this machine — the passthrough.
    Local,
}

impl Platform {
    /// The platform's name as the config, the state document and the CLI spell
    /// it (`accounts.<name>`, `posted_to.<name>`, `--source <name>`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TikTok => "tiktok",
            Self::Instagram => "instagram",
            Self::YouTube => "youtube",
            Self::Local => "local",
        }
    }

    /// Parse a platform name, case-insensitively.
    ///
    /// `None` for anything else — including `x` and `all`, which are source
    /// *names* the CLI accepts but not candidate platforms.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "tiktok" => Some(Self::TikTok),
            "instagram" | "ig" => Some(Self::Instagram),
            "youtube" | "yt" => Some(Self::YouTube),
            "local" => Some(Self::Local),
            _ => None,
        }
    }

    /// True for the three platforms that need a [`Fetcher`].
    #[must_use]
    pub fn is_remote(self) -> bool {
        !matches!(self, Self::Local)
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// What a caller asks for: one candidate, named by platform and id/URL, or by
/// an explicit local path.
///
/// A candidate is *data* — it is what a batch command holds after reading a
/// schedule entry, a `posted_videos` record or a `failures` row — so it carries
/// no config and no service handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The platform the candidate comes from.
    pub platform: Platform,
    /// The platform's own video id, or a URL on that platform.
    ///
    /// For [`Platform::Local`] this is the path (a file or a directory).
    pub id: String,
}

impl Candidate {
    /// A candidate on a remote platform.
    #[must_use]
    pub fn remote(platform: Platform, id: impl Into<String>) -> Self {
        Self {
            platform,
            id: id.into(),
        }
    }

    /// A candidate that is a local file or directory.
    #[must_use]
    pub fn local(path: impl Into<String>) -> Self {
        Self {
            platform: Platform::Local,
            id: path.into(),
        }
    }

    /// The `state.json` key the shipped engine records this candidate under.
    ///
    /// The shipped engine keys `posted_videos` by the source's own id, so this
    /// is the raw id — **not** [`VideoMetadata::composite_id`], which namespaces
    /// it. A batch caller that recorded under the composite id would leave the
    /// next cycle's `filter_new` question unanswered.
    #[must_use]
    pub fn record_id(&self) -> &str {
        &self.id
    }
}

/// A candidate resolved to a local file plus its metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedSource {
    /// The local file the publish path will read.
    ///
    /// Always a path that exists and is a file when [`Source::resolve`] returns
    /// `Ok` — a fetcher that reports success without producing one is a
    /// [`SourceError::MissingMedia`], not a silent empty publish.
    pub path: PathBuf,
    /// The metadata the publish path needs (caption, description, duration,
    /// content type, author, timestamp, source-specific extras).
    pub metadata: VideoMetadata,
    /// The media's MIME type, derived from the file's extension.
    ///
    /// `application/octet-stream` for an extension the crate does not know —
    /// the honest answer, and the one the publish path can still send.
    pub mime: String,
    /// The format the fetcher used (`"cached"`, a format name, `"local"`).
    pub format_used: String,
}

impl ResolvedSource {
    /// The path as a string, for a caller that stores it in a `PostRequest`.
    #[must_use]
    pub fn path_string(&self) -> String {
        self.path.display().to_string()
    }
}

/// A candidate that could not be resolved.
///
/// Every variant names the candidate it belongs to, so a batch caller can
/// report the failure per candidate and keep going. `Display` renders the
/// sentence a human reads; the variant is what a caller branches on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// The platform is remote and no [`Fetcher`] was supplied.
    ///
    /// A caller that builds a [`Source`] without a fetcher can still resolve
    /// local candidates; asking it for a remote one is a configuration mistake,
    /// and it is reported as one rather than as a network failure.
    NoFetcher {
        /// The candidate's platform.
        platform: Platform,
        /// The candidate's id.
        id: String,
    },
    /// The fetcher could not produce the media, with its own sentence.
    FetchFailed {
        /// The candidate's platform.
        platform: Platform,
        /// The candidate's id.
        id: String,
        /// The fetcher's own error sentence (yt-dlp's stderr, a bot-detection
        /// sentence, a timeout).
        error: String,
    },
    /// The fetcher reported success but the file it named is absent or empty.
    ///
    /// This is the "success that is not a success" case: a scripted or real
    /// fetcher that exits 0 without writing the file must not become a publish
    /// of a path that does not exist.
    MissingMedia {
        /// The candidate's platform.
        platform: Platform,
        /// The candidate's id.
        id: String,
        /// The path the fetcher claimed.
        path: String,
    },
    /// A local candidate's path does not exist.
    LocalNotFound {
        /// The path as the candidate named it.
        path: String,
    },
    /// A local candidate's path exists but is not a media file.
    ///
    /// A directory is not a candidate — a caller that wants a directory listed
    /// asks [`SourceService`](crate::service::SourceService), which groups it
    /// into carousels. Resolving a directory here would silently pick one file.
    LocalNotMedia {
        /// The path as the candidate named it.
        path: String,
        /// The extension the crate did not recognise (empty when there is none).
        extension: String,
    },
    /// The platform is not one this crate can fetch a candidate from.
    UnsupportedPlatform {
        /// The name the caller asked for.
        name: String,
    },
}

impl SourceError {
    /// The candidate's platform, when the error belongs to one.
    #[must_use]
    pub fn platform(&self) -> Option<Platform> {
        match self {
            Self::NoFetcher { platform, .. }
            | Self::FetchFailed { platform, .. }
            | Self::MissingMedia { platform, .. } => Some(*platform),
            Self::LocalNotFound { .. } | Self::LocalNotMedia { .. } => Some(Platform::Local),
            Self::UnsupportedPlatform { .. } => None,
        }
    }

    /// The candidate's id, when the error belongs to one.
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::NoFetcher { id, .. }
            | Self::FetchFailed { id, .. }
            | Self::MissingMedia { id, .. } => Some(id),
            Self::LocalNotFound { path } | Self::LocalNotMedia { path, .. } => Some(path),
            Self::UnsupportedPlatform { .. } => None,
        }
    }

    /// A stable machine-readable code, for a caller that renders a row.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoFetcher { .. } => "SOURCE_NO_FETCHER",
            Self::FetchFailed { .. } => "SOURCE_FETCH_FAILED",
            Self::MissingMedia { .. } => "SOURCE_MISSING_MEDIA",
            Self::LocalNotFound { .. } => "SOURCE_LOCAL_NOT_FOUND",
            Self::LocalNotMedia { .. } => "SOURCE_LOCAL_NOT_MEDIA",
            Self::UnsupportedPlatform { .. } => "SOURCE_UNSUPPORTED_PLATFORM",
        }
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoFetcher { platform, id } => write!(
                formatter,
                "no fetcher for {platform} candidate {id}: this source was built without one"
            ),
            Self::FetchFailed {
                platform,
                id,
                error,
            } => write!(
                formatter,
                "failed to fetch {platform} candidate {id}: {error}"
            ),
            Self::MissingMedia { platform, id, path } => write!(
                formatter,
                "{platform} candidate {id} reported success but produced no media at {path}"
            ),
            Self::LocalNotFound { path } => write!(formatter, "local candidate not found: {path}"),
            Self::LocalNotMedia { path, extension } => {
                if extension.is_empty() {
                    write!(formatter, "local candidate is not a media file: {path}")
                } else {
                    write!(
                        formatter,
                        "local candidate is not a media file: {path} ({extension})"
                    )
                }
            }
            Self::UnsupportedPlatform { name } => {
                write!(formatter, "no source for platform '{name}'")
            }
        }
    }
}

impl std::error::Error for SourceError {}

/// What a remote platform's fetch produced.
///
/// The fetcher returns the file it wrote **and** the metadata it read on the
/// way; a fetcher that knows nothing beyond the id returns
/// [`FetchedMedia::bare`], and [`Source`] fills the rest in from the candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchedMedia {
    /// The local file the fetcher wrote.
    pub path: PathBuf,
    /// The metadata the fetcher read, when it read any.
    pub metadata: Option<VideoMetadata>,
    /// The format the fetcher used (`"cached"`, a format name).
    pub format_used: String,
}

impl FetchedMedia {
    /// A fetch that produced a file and no metadata.
    #[must_use]
    pub fn bare(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            metadata: None,
            format_used: String::new(),
        }
    }

    /// A fetch that produced a file and the metadata it read.
    #[must_use]
    pub fn with_metadata(path: impl Into<PathBuf>, metadata: VideoMetadata) -> Self {
        Self {
            path: path.into(),
            metadata: Some(metadata),
            format_used: String::new(),
        }
    }

    /// Name the format the fetch used.
    #[must_use]
    pub fn in_format(mut self, format: impl Into<String>) -> Self {
        self.format_used = format.into();
        self
    }
}

/// The remote half: one platform's candidate → one local file.
///
/// Implementations are the shipped `yt-dlp` child process
/// ([`YtDlpFetcher`](crate::ytdlp::YtDlpFetcher)) and the in-memory
/// [`ScriptedFetcher`]. The trait is object-safe on purpose: a caller holds a
/// `&dyn Fetcher` and a test swaps the whole network half for a script.
pub trait Fetcher {
    /// Fetch one candidate's media into `output_dir`.
    ///
    /// `id` is the platform's own id or a URL on that platform. The returned
    /// path must be a file that exists; [`Source`] checks that and reports
    /// [`SourceError::MissingMedia`] when it is not.
    fn fetch(
        &self,
        platform: Platform,
        id: &str,
        output_dir: &Path,
    ) -> Result<FetchedMedia, String>;
}

/// A scripted fetcher: in-memory, no process, no socket.
///
/// Each `(platform, id)` is either a file to hand back or a sentence to fail
/// with. An unscripted candidate is a failure naming itself, so a test that
/// forgets to script a case sees a typed error rather than a silent success.
#[derive(Debug, Clone, Default)]
pub struct ScriptedFetcher {
    entries: std::collections::BTreeMap<(Platform, String), ScriptedEntry>,
}

#[derive(Debug, Clone)]
enum ScriptedEntry {
    /// Boxed: a `FetchedMedia` carries a `VideoMetadata` and is ~344 bytes,
    /// while a failure sentence is 24 — the enum would otherwise be sized for
    /// the media case on every entry.
    Media(Box<FetchedMedia>),
    Failure(String),
}

impl ScriptedFetcher {
    /// An empty script.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Script a successful fetch: `path` is handed back as the media file.
    ///
    /// The path is not created — a test that wants a real file writes one and
    /// scripts that path, which is what makes [`SourceError::MissingMedia`]
    /// reachable.
    pub fn media(
        &mut self,
        platform: Platform,
        id: &str,
        path: impl Into<PathBuf>,
        metadata: Option<VideoMetadata>,
    ) -> &mut Self {
        let mut fetched = FetchedMedia::bare(path);
        fetched.metadata = metadata;
        self.entries.insert(
            (platform, id.to_string()),
            ScriptedEntry::Media(Box::new(fetched.in_format("scripted"))),
        );
        self
    }

    /// Script a failing fetch with the platform's own sentence.
    pub fn failure(&mut self, platform: Platform, id: &str, error: &str) -> &mut Self {
        self.entries.insert(
            (platform, id.to_string()),
            ScriptedEntry::Failure(error.to_string()),
        );
        self
    }

    /// How many candidates are scripted.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when nothing is scripted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl Fetcher for ScriptedFetcher {
    fn fetch(
        &self,
        platform: Platform,
        id: &str,
        _output_dir: &Path,
    ) -> Result<FetchedMedia, String> {
        match self.entries.get(&(platform, id.to_string())) {
            Some(ScriptedEntry::Media(media)) => Ok((**media).clone()),
            Some(ScriptedEntry::Failure(error)) => Err(error.clone()),
            None => Err(format!("no scripted fetch for {platform} candidate {id}")),
        }
    }
}

/// The candidate resolver: local passthrough, remote through a [`Fetcher`].
///
/// ```no_run
/// use xpst_source::candidate::{Candidate, Platform, Source};
///
/// let source = Source::new(None);
/// let resolved = source.resolve(&Candidate::local("/media/clip.mp4"), std::path::Path::new("/tmp"));
/// ```
pub struct Source<'a> {
    fetcher: Option<&'a dyn Fetcher>,
}

impl<'a> Source<'a> {
    /// A resolver with an optional fetcher.
    ///
    /// `None` is a valid resolver: it answers local candidates and reports
    /// [`SourceError::NoFetcher`] for a remote one.
    #[must_use]
    pub fn new(fetcher: Option<&'a dyn Fetcher>) -> Self {
        Self { fetcher }
    }

    /// A resolver for the three remote platforms.
    #[must_use]
    pub fn with_fetcher(fetcher: &'a dyn Fetcher) -> Self {
        Self {
            fetcher: Some(fetcher),
        }
    }

    /// Resolve one candidate into a local file plus metadata.
    ///
    /// `output_dir` is where a remote fetch writes; a local candidate ignores it
    /// (its file already exists).
    pub fn resolve(
        &self,
        candidate: &Candidate,
        output_dir: &Path,
    ) -> Result<ResolvedSource, SourceError> {
        match candidate.platform {
            Platform::Local => resolve_local(&candidate.id),
            platform => self.resolve_remote(platform, candidate, output_dir),
        }
    }

    /// Resolve a candidate named by a platform string and an id.
    ///
    /// The string form is what a CLI flag or a `state.json` record carries;
    /// [`SourceError::UnsupportedPlatform`] is the typed answer for a name this
    /// crate cannot fetch.
    pub fn resolve_named(
        &self,
        platform: &str,
        id: &str,
        output_dir: &Path,
    ) -> Result<ResolvedSource, SourceError> {
        let Some(platform) = Platform::parse(platform) else {
            return Err(SourceError::UnsupportedPlatform {
                name: platform.to_string(),
            });
        };
        self.resolve(&Candidate::remote(platform, id), output_dir)
    }

    fn resolve_remote(
        &self,
        platform: Platform,
        candidate: &Candidate,
        output_dir: &Path,
    ) -> Result<ResolvedSource, SourceError> {
        let Some(fetcher) = self.fetcher else {
            return Err(SourceError::NoFetcher {
                platform,
                id: candidate.id.clone(),
            });
        };
        let fetched = fetcher
            .fetch(platform, &candidate.id, output_dir)
            .map_err(|error| SourceError::FetchFailed {
                platform,
                id: candidate.id.clone(),
                error,
            })?;
        if !is_media_file(&fetched.path) {
            return Err(SourceError::MissingMedia {
                platform,
                id: candidate.id.clone(),
                path: fetched.path.display().to_string(),
            });
        }
        let metadata = fetched
            .metadata
            .clone()
            .unwrap_or_else(|| bare_metadata(platform, candidate));
        Ok(ResolvedSource {
            mime: mime_for(&fetched.path),
            path: fetched.path,
            metadata,
            format_used: fetched.format_used,
        })
    }
}

/// A local candidate: the file itself, with metadata read from the filesystem.
fn resolve_local(raw: &str) -> Result<ResolvedSource, SourceError> {
    let expanded = xpst_config::expand_home(raw);
    let path = PathBuf::from(&expanded);
    if !path.exists() {
        return Err(SourceError::LocalNotFound {
            path: raw.to_string(),
        });
    }
    if !path.is_file() {
        return Err(SourceError::LocalNotMedia {
            path: raw.to_string(),
            extension: String::new(),
        });
    }
    let suffix = extension_of(&path);
    if !ALL.contains(&suffix.as_str()) {
        return Err(SourceError::LocalNotMedia {
            path: raw.to_string(),
            extension: suffix,
        });
    }
    let metadata = local_metadata(&path);
    Ok(ResolvedSource {
        mime: mime_for(&path),
        path,
        metadata,
        format_used: "local".to_string(),
    })
}

/// The metadata a local file carries on its own.
///
/// The shipped `LocalSource` reads the same facts: the id is the stem, the
/// caption is the stem, the content type comes from the extension, and the size
/// rides in `extra`. Duration is `0.0` — a local file's duration needs a probe,
/// which is the publish path's job, not the source's.
fn local_metadata(path: &Path) -> VideoMetadata {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_string();
    let size = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    VideoMetadata {
        video_id: stem.clone(),
        url: path.display().to_string(),
        caption: stem,
        description: String::new(),
        duration: 0.0,
        content_type: extensions::media_kind(&path.display().to_string()).to_string(),
        source_platform: Platform::Local.as_str().to_string(),
        author: String::new(),
        media_paths: vec![path.display().to_string()],
        timestamp: String::new(),
        extra: serde_json::json!({ "size": size }),
    }
}

/// The metadata for a remote candidate whose fetcher read none.
fn bare_metadata(platform: Platform, candidate: &Candidate) -> VideoMetadata {
    VideoMetadata {
        video_id: candidate.id.clone(),
        url: candidate.id.clone(),
        caption: String::new(),
        description: String::new(),
        duration: 0.0,
        content_type: "video".to_string(),
        source_platform: platform.as_str().to_string(),
        author: String::new(),
        media_paths: Vec::new(),
        timestamp: String::new(),
        extra: serde_json::Value::Null,
    }
}

/// True when `path` is an existing, non-empty file.
fn is_media_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

/// `Path(path).suffix.lower()` — `.mp4`, or empty.
fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .unwrap_or_default()
}

/// The MIME type for a media file, by extension.
///
/// The same table the publish path needs to declare a media type; an unknown
/// extension is `application/octet-stream` rather than a guess.
#[must_use]
pub fn mime_for(path: &Path) -> String {
    let mime = match extension_of(path).as_str() {
        ".mp4" | ".m4v" => "video/mp4",
        ".mov" => "video/quicktime",
        ".avi" => "video/x-msvideo",
        ".mkv" => "video/x-matroska",
        ".webm" => "video/webm",
        ".flv" => "video/x-flv",
        ".wmv" => "video/x-ms-wmv",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".png" => "image/png",
        ".gif" => "image/gif",
        ".webp" => "image/webp",
        ".bmp" => "image/bmp",
        ".tiff" => "image/tiff",
        _ => "application/octet-stream",
    };
    mime.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("xpst-candidate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn a_platform_round_trips_through_its_name() {
        for platform in [
            Platform::TikTok,
            Platform::Instagram,
            Platform::YouTube,
            Platform::Local,
        ] {
            assert_eq!(Platform::parse(platform.as_str()), Some(platform));
        }
        assert_eq!(Platform::parse("YouTube"), Some(Platform::YouTube));
        assert_eq!(Platform::parse("x"), None);
        assert_eq!(Platform::parse("all"), None);
    }

    #[test]
    fn a_local_candidate_is_a_passthrough() {
        let dir = scratch("passthrough");
        let file = dir.join("clip.mp4");
        std::fs::write(&file, b"payload").expect("write");
        let source = Source::new(None);
        let resolved = source
            .resolve(&Candidate::local(file.display().to_string()), &dir)
            .expect("a local file resolves");
        assert_eq!(resolved.path, file);
        assert_eq!(resolved.mime, "video/mp4");
        assert_eq!(resolved.format_used, "local");
        assert_eq!(resolved.metadata.video_id, "clip");
        assert_eq!(resolved.metadata.content_type, "video");
        assert_eq!(resolved.metadata.source_platform, "local");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_local_candidate_is_typed() {
        let dir = scratch("missing");
        let source = Source::new(None);
        let error = source
            .resolve(
                &Candidate::local(dir.join("nope.mp4").display().to_string()),
                &dir,
            )
            .expect_err("a missing file must fail");
        assert!(matches!(error, SourceError::LocalNotFound { .. }));
        assert_eq!(error.code(), "SOURCE_LOCAL_NOT_FOUND");
        assert_eq!(error.platform(), Some(Platform::Local));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_directory_is_not_a_candidate() {
        let dir = scratch("directory");
        let source = Source::new(None);
        let error = source
            .resolve(&Candidate::local(dir.display().to_string()), &dir)
            .expect_err("a directory must fail");
        assert!(matches!(error, SourceError::LocalNotMedia { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_non_media_file_is_typed_with_its_extension() {
        let dir = scratch("nonmedia");
        let file = dir.join("notes.txt");
        std::fs::write(&file, b"text").expect("write");
        let source = Source::new(None);
        let error = source
            .resolve(&Candidate::local(file.display().to_string()), &dir)
            .expect_err("a text file must fail");
        match error {
            SourceError::LocalNotMedia { extension, .. } => assert_eq!(extension, ".txt"),
            other => panic!("expected LocalNotMedia, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_remote_candidate_without_a_fetcher_is_typed() {
        let dir = scratch("nofetcher");
        let source = Source::new(None);
        let error = source
            .resolve(&Candidate::remote(Platform::TikTok, "111"), &dir)
            .expect_err("no fetcher must fail");
        match error {
            SourceError::NoFetcher { platform, id } => {
                assert_eq!(platform, Platform::TikTok);
                assert_eq!(id, "111");
            }
            other => panic!("expected NoFetcher, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_scripted_fetch_resolves_to_the_file_it_names() {
        let dir = scratch("scripted");
        let file = dir.join("111.mp4");
        std::fs::write(&file, b"payload").expect("write");
        let mut fetcher = ScriptedFetcher::new();
        fetcher.media(Platform::TikTok, "111", &file, None);
        let source = Source::with_fetcher(&fetcher);
        let resolved = source
            .resolve(&Candidate::remote(Platform::TikTok, "111"), &dir)
            .expect("a scripted fetch resolves");
        assert_eq!(resolved.path, file);
        assert_eq!(resolved.metadata.video_id, "111");
        assert_eq!(resolved.metadata.source_platform, "tiktok");
        assert_eq!(resolved.format_used, "scripted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_scripted_failure_is_typed_and_names_the_candidate() {
        let dir = scratch("scriptedfail");
        let mut fetcher = ScriptedFetcher::new();
        fetcher.failure(Platform::Instagram, "abc", "login required");
        let source = Source::with_fetcher(&fetcher);
        let error = source
            .resolve(&Candidate::remote(Platform::Instagram, "abc"), &dir)
            .expect_err("a scripted failure must fail");
        match &error {
            SourceError::FetchFailed {
                platform,
                id,
                error,
            } => {
                assert_eq!(*platform, Platform::Instagram);
                assert_eq!(id, "abc");
                assert_eq!(error, "login required");
            }
            other => panic!("expected FetchFailed, got {other:?}"),
        }
        assert_eq!(error.code(), "SOURCE_FETCH_FAILED");
        assert_eq!(error.platform(), Some(Platform::Instagram));
        assert_eq!(error.id(), Some("abc"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_success_without_a_file_is_missing_media() {
        let dir = scratch("missingmedia");
        let mut fetcher = ScriptedFetcher::new();
        fetcher.media(Platform::YouTube, "vid", dir.join("absent.mp4"), None);
        let source = Source::with_fetcher(&fetcher);
        let error = source
            .resolve(&Candidate::remote(Platform::YouTube, "vid"), &dir)
            .expect_err("a success with no file must fail");
        assert!(matches!(error, SourceError::MissingMedia { .. }));
        assert_eq!(error.code(), "SOURCE_MISSING_MEDIA");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsupported_platform_name_is_typed() {
        let dir = scratch("unsupported");
        let source = Source::new(None);
        let error = source
            .resolve_named("myspace", "1", &dir)
            .expect_err("an unknown platform must fail");
        match error {
            SourceError::UnsupportedPlatform { name } => assert_eq!(name, "myspace"),
            other => panic!("expected UnsupportedPlatform, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_mime_table_covers_every_media_extension() {
        for extension in ALL {
            let mime = mime_for(Path::new(&format!("clip{extension}")));
            assert_ne!(
                mime, "application/octet-stream",
                "{extension} must have a MIME type"
            );
        }
        assert_eq!(
            mime_for(Path::new("clip.unknown")),
            "application/octet-stream"
        );
    }
}
