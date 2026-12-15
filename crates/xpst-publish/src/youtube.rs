//! The YouTube [`DestinationPublisher`]: the resumable `videos.insert` driver
//! behind the pipeline's provider boundary.
//!
//! Design §5 tranche 6. What this module is, and is not:
//!
//! * **It is an adapter, not a pipeline.** The pipeline owns the order (limits
//!   decision → provider call → honest outcome → state write) and the retry
//!   budget. This module translates one [`DestinationIntent`] into one
//!   `videos.insert` upload and translates the answer back into exactly one
//!   [`ProviderOutcome`]. It never decides whether to publish.
//! * **It never claims what Google did not confirm.** `Published` only when the
//!   upload returned a usable video id; `Unknown` when the finalising request
//!   produced no response (the session may have closed and published);
//!   `RateLimited` when Google said so, with the `Retry-After` number rather
//!   than just the sentence.
//! * **A server-side id is not idempotent by construction.** YouTube mints the
//!   video id, so a retry after a lost answer can publish a second video. That
//!   is why a lost answer is `Unknown` (never `Failed`) and why
//!   [`DestinationPublisher::reconcile`] answers `Unknown` unless a read-back
//!   seam is supplied: the honest answer keeps the destination blocked instead
//!   of retried blind (design risk #6 / #10).
//!
//! ## The blocking/async boundary (design risk #11)
//!
//! The upload driver is async and its transport is async, so nothing here needs
//! `spawn_blocking` — but the *media source* reads a file, and a file read on
//! the executor thread is the same defect in a different costume. [`FileMedia`]
//! reads through `tokio::task::spawn_blocking`, so the driver's `await` yields
//! to the runtime instead of stalling it. A test drives the whole adapter from
//! inside a `tokio` runtime to prove it.
//!
//! ## What is deliberately different from the shipped engine
//!
//! * **Metadata past a limit is refused, never trimmed.** Python slices the
//!   title to 100 characters and the description to 5 000, which silently
//!   publishes a different video than the one the user described. The Rust
//!   driver refuses with the measured length and the limit
//!   (`YOUTUBE_TITLE_TOO_LONG`), which is the same rule the preflight applies.
//! * **A lost finalise is `unconfirmed`, not a retry.** Python's
//!   `_execute_upload` loops `next_chunk()` until it gets a response, so a lost
//!   answer is retried inside the call — and a retry of a finalise that already
//!   published is a second video. The Rust driver reports the unknown and stops.
//! * **The mode is resolved from the probe, never guessed.** An unmeasurable or
//!   ambiguous file is refused with the question (`--shorts` / `--long`), which
//!   is `xpst-provider-youtube`'s `mode` module, not a second implementation.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use xpst_core::envelope::VideoMode;
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent};
use xpst_pipeline::outcome::FailureClass;
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome, ReconcileOutcome};
use xpst_provider_youtube::token::{AccessToken, TokenError, TokenSource};
use xpst_provider_youtube::transport::{HttpResponse, MediaSource, Transport, TransportError};
use xpst_provider_youtube::upload::{
    FailureClass as UploadClass, NoReconciler, Privacy, ReconcileRequest, ReconcileVerdict,
    Reconciler, UploadFailure, UploadPlan, Uploader, VideoMetadata,
};
use xpst_provider_youtube::HttpRequest;

/// The platform id this adapter publishes to.
pub const PLATFORM: &str = "youtube";

/// The YouTube destination, as the pipeline sees it.
///
/// Generic over the transport and the token source so the same adapter runs
/// against the live HTTP stack (`HttpTransport<ReqwestAdapter>`) and against the
/// scripted fake (`HttpTransport<RecordingAdapter>`) with no code path
/// difference — which is what makes the behaviour proof meaningful.
pub struct YouTubePublisher<T, K, R = NoReconciler> {
    transport: T,
    tokens: K,
    /// The read-back seam a lost session consults. [`NoReconciler`] is the
    /// honest default: with no read-back, a lost session stays unconfirmed.
    ///
    /// A type parameter rather than a boxed trait object because the provider
    /// crate's `Reconciler` returns `impl Future` (it is not dyn-compatible),
    /// and because the driver is generic over it for the same reason.
    reconciler: R,
    /// The upload endpoint, overridable so a test can point at a fake host.
    endpoint: String,
    /// `accounts.youtube.video_mode` (`auto` asks the probe).
    configured_mode: String,
    /// The facts the last attempt put on the wire, which a read-back has to
    /// match on.
    ///
    /// A reconcile is asked about a delivery key, and the key alone names no
    /// video (YouTube mints the id). The facts a read-back needs are the ones
    /// the lost attempt put on the wire, so the adapter keeps them: the metadata
    /// (title, tags, privacy), the mode, and the bytes submitted. A fresh
    /// process that never saw the attempt has the defaults, and its reconciler
    /// answers `Unknown` — which is the honest answer.
    ///
    /// Behind a lock because `DestinationPublisher::reconcile` takes `&self`
    /// (the set is shared across destinations) while `publish` is what records
    /// them.
    last_attempt: std::sync::Arc<std::sync::Mutex<LastAttempt>>,
}

/// What the last attempt put on the wire.
#[derive(Debug, Clone)]
struct LastAttempt {
    metadata: VideoMetadata,
    mode: VideoMode,
    bytes_submitted: u64,
}

impl Default for LastAttempt {
    fn default() -> Self {
        Self {
            // No attempt has happened yet, so there is no metadata to
            // record; this placeholder is overwritten before any upload
            // and is never sent. (It used to ride on from_caption's
            // fabricated "New video" title, which chunk 3b removed.)
            metadata: VideoMetadata {
                title: String::new(),
                description: String::new(),
                tags: Vec::new(),
                category_id: String::new(),
                privacy: Privacy::Public,
                made_for_kids: false,
            },
            mode: VideoMode::Shorts,
            bytes_submitted: 0,
        }
    }
}

impl<T: Clone, K: Clone, R: Clone> Clone for YouTubePublisher<T, K, R> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            tokens: self.tokens.clone(),
            reconciler: self.reconciler.clone(),
            endpoint: self.endpoint.clone(),
            configured_mode: self.configured_mode.clone(),
            last_attempt: std::sync::Arc::clone(&self.last_attempt),
        }
    }
}

impl<T, K> YouTubePublisher<T, K, NoReconciler> {
    /// Wrap a transport and a token source, with no read-back seam.
    #[must_use]
    pub fn new(transport: T, tokens: K) -> Self {
        Self {
            transport,
            tokens,
            reconciler: NoReconciler,
            endpoint: xpst_provider_youtube::capability::UPLOAD_ENDPOINT.to_owned(),
            configured_mode: "auto".to_owned(),
            last_attempt: std::sync::Arc::new(std::sync::Mutex::new(LastAttempt::default())),
        }
    }
}

impl<T, K, R> YouTubePublisher<T, K, R> {
    /// Supply the read-back seam a lost session consults.
    #[must_use]
    pub fn with_reconciler<R2: Reconciler>(self, reconciler: R2) -> YouTubePublisher<T, K, R2> {
        YouTubePublisher {
            transport: self.transport,
            tokens: self.tokens,
            reconciler,
            endpoint: self.endpoint,
            configured_mode: self.configured_mode,
            last_attempt: self.last_attempt,
        }
    }

    /// Set `accounts.youtube.video_mode` (`auto`, `shorts` or `long`).
    #[must_use]
    pub fn with_configured_mode(mut self, mode: impl Into<String>) -> Self {
        self.configured_mode = mode.into();
        self
    }

    /// Point the upload at another endpoint (a test's fake host).
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// The transport underneath, for a test that wants to inspect what was sent.
    #[must_use]
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// The upload endpoint this adapter posts to.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

/// The `privacyStatus` a request asks for.
///
/// `None` is "nothing was requested", which is NOT `public`: the shipped
/// uploader defaults to `public` only because it has no other source, and the
/// design keeps `--visibility` defaultless (risk #8). The adapter therefore
/// applies `public` for `None` — the platform's own default — and refuses a
/// value the API does not accept rather than coercing it.
///
/// The refusal is the shipped uploader's own sentence, `Invalid YouTube
/// visibility {visibility!r}: …` — Python's `!r` on a string is the single-quoted
/// repr, so `friends-only` renders as `'friends-only'`. A paraphrase here is a
/// different document for the same fact.
pub fn privacy_for(visibility: Option<&str>) -> Result<Privacy, String> {
    match visibility {
        None => Ok(Privacy::Public),
        Some(raw) => Privacy::parse(raw).ok_or_else(|| {
            format!("Invalid YouTube visibility '{raw}': must be one of public, unlisted, private")
        }),
    }
}

/// The mode a request asks for, from the frozen intent.
fn mode_for(intent: &DestinationIntent) -> Option<VideoMode> {
    intent.mode
}

/// A file-backed [`MediaSource`] that never blocks the executor thread.
///
/// The driver asks for exactly the range it needs, so resuming after a 308 never
/// re-reads or re-sends earlier bytes; the read itself runs on the blocking pool
/// because `std::fs` is synchronous.
#[derive(Debug, Clone)]
pub struct FileMedia {
    path: PathBuf,
    /// The file, opened once at construction and held for the whole
    /// upload (H-11): the size is measured on this handle, so a file
    /// swapped mid-upload cannot change the total under the driver.
    file: std::sync::Arc<std::fs::File>,
    total: u64,
}

impl FileMedia {
    /// Open a file for upload, measuring it once on the open handle.
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = std::fs::File::open(&path)?;
        let total = file.metadata()?.len();
        Ok(Self {
            path,
            file: std::sync::Arc::new(file),
            total,
        })
    }

    /// The file this source reads.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Positioned read of exactly `len` bytes at `offset` from a held file.
///
/// Retries on `ErrorKind::Interrupted` (EINTR) and verifies the exact byte
/// count: a short read means the file shrank under the upload, which is an
/// error, never a shorter chunk.
#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, offset: u64, len: u64) -> Result<Vec<u8>, std::io::Error> {
    use std::os::unix::fs::FileExt;
    let mut buffer = vec![0u8; usize::try_from(len).unwrap_or(usize::MAX)];
    let mut filled = 0usize;
    while filled < buffer.len() {
        match file.read_at(&mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if filled != buffer.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("{len} bytes requested at offset {offset}, {filled} available"),
        ));
    }
    Ok(buffer)
}

impl MediaSource for FileMedia {
    fn total_bytes(&self) -> u64 {
        self.total
    }

    fn read_range(
        &self,
        offset: u64,
        len: u64,
    ) -> impl std::future::Future<Output = Result<Vec<u8>, std::io::Error>> + Send {
        let file = std::sync::Arc::clone(&self.file);
        async move {
            tokio::task::spawn_blocking(move || {
                #[cfg(unix)]
                {
                    read_exact_at(&file, offset, len)
                }
                #[cfg(not(unix))]
                {
                    use std::io::{Read, Seek, SeekFrom};
                    // Positioned reads are the Unix seam; elsewhere a
                    // cloned handle with seek+read keeps the same contract.
                    let mut handle = file.try_clone()?;
                    handle.seek(SeekFrom::Start(offset))?;
                    let mut buffer = vec![0u8; usize::try_from(len).unwrap_or(usize::MAX)];
                    let mut filled = 0usize;
                    while filled < buffer.len() {
                        match handle.read(&mut buffer[filled..]) {
                            Ok(0) => break,
                            Ok(n) => filled += n,
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                                continue
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    if filled != buffer.len() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            format!("{len} bytes requested at offset {offset}, {filled} available"),
                        ));
                    }
                    Ok(buffer)
                }
            })
            .await
            .map_err(|error| std::io::Error::other(format!("media read task failed: {error}")))?
        }
    }
}

/// A token source that hands out one already-minted token.
///
/// The live path builds a `GoogleTokenSource` over `yup-oauth2`; this is what a
/// test uses, and what a caller with a token in hand (a resumed run) uses.
#[derive(Debug, Clone)]
pub struct FixedToken {
    token: AccessToken,
}

impl FixedToken {
    #[must_use]
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: AccessToken::new(token, None),
        }
    }
}

impl TokenSource for FixedToken {
    fn access_token(
        &self,
    ) -> impl std::future::Future<Output = Result<AccessToken, TokenError>> + Send {
        let token = self.token.clone();
        async move {
            // H-06: an empty stored token is a missing credential, never a
            // value to send as `Authorization: Bearer ` — it fails here,
            // before any request is built.
            if token.expose_secret().trim().is_empty() {
                return Err(TokenError::NeedsReauth {
                    detail: "no YouTube access token is stored; run 'xpst auth youtube'                              to reconnect."
                        .to_owned(),
                });
            }
            Ok(token)
        }
    }

    fn force_refresh(
        &self,
    ) -> impl std::future::Future<Output = Result<AccessToken, TokenError>> + Send {
        // A fixed token has no grant to refresh with; "refreshing" it can
        // only re-check the same rule as `access_token`.
        self.access_token()
    }
}

/// The metadata a caption produces, in the shipped engine's shape.
///
/// The first line is the title, the rest the description, `#hashtags` become
/// tags, and a Short carries `#Shorts` in its title. `xpst-provider-youtube`
/// owns the derivation and the limits; this only supplies the mode and the
/// privacy the request asked for.
fn metadata_for(
    caption: &str,
    mode: VideoMode,
    privacy: Privacy,
) -> Result<VideoMetadata, xpst_provider_youtube::upload::MetadataRefusal> {
    Ok(VideoMetadata::from_caption(caption, mode)?.with_privacy(privacy))
}

/// The uploader's own metadata for a failure, which the MCP document serves.
fn failure_metadata(failure: &UploadFailure) -> serde_json::Value {
    let mut metadata = serde_json::Map::new();
    metadata.insert("code".to_owned(), serde_json::json!(failure.code));
    metadata.insert(
        "retry_after_s".to_owned(),
        serde_json::json!(failure.retry_after.map(|delay| delay.as_secs())),
    );
    if let Some(status) = failure.status {
        metadata.insert("status".to_owned(), serde_json::json!(status));
    }
    serde_json::Value::Object(metadata)
}

/// `quality_report` — the shipped upload service's own fidelity record.
///
/// `upload_to_platform` builds `{"transcoded": encoded_path != video_path}`,
/// adds the probed width/height/bit rate when the probe answers, and then
/// `quality_report["preflight"] = verify_media(...).to_dict()`. The Rust engine
/// never re-encodes (the adapter uploads the file it was given), so
/// `transcoded` is false; the preflight is `xpst-media`'s own verdict, which is
/// the same check list the shipped `verify_media` produces.
fn quality_report(path: &str) -> serde_json::Value {
    let verdict = xpst_media::specs::verify_media(Path::new(path), PLATFORM, false);
    let checks: Vec<serde_json::Value> = verdict
        .checks
        .iter()
        .map(|check| {
            serde_json::json!({
                "name": check.name,
                "status": check.status.as_str(),
                "detail": check.detail,
            })
        })
        .collect();
    let ok = !verdict
        .checks
        .iter()
        .any(|check| check.status == xpst_core::preflight::CheckStatus::Error);
    // The shipped `MediaReport.to_dict()` key order: path, platform, ok, checks.
    // The fixture that compared the parsed objects was `json.dumps(...,
    // sort_keys=True)` and was removed with the parity harness in M0.2; the
    // order here is the shipped one for a reader.
    serde_json::json!({
        "transcoded": false,
        "preflight": {
            "path": path,
            "platform": PLATFORM,
            "ok": ok,
            "checks": checks,
        },
    })
}

/// The `ProviderOutcome` for one upload failure.
fn outcome_for(failure: UploadFailure) -> ProviderOutcome {
    let detail = xpst_core::errors::truncate_error(&failure.message);
    match failure.class {
        // A lost answer is not a failure: the video may be live, so the
        // destination stays blocked until a read-back settles it.
        UploadClass::Unconfirmed => ProviderOutcome::Unknown {
            detail,
            code: Some(failure.code.to_owned()),
            metadata: serde_json::Map::new(),
        },
        UploadClass::NeedsReauth => ProviderOutcome::Failed {
            class: FailureClass::Permanent,
            code: failure.code.to_owned(),
            detail,
            metadata: serde_json::json!({"code": "auth"}),
            // The shipped uploader's `YOUTUBE_AUTH_EXPIRED` result declares no
            // retryability, so the row carries neither key.
            declared_retryable: false,
        },
        UploadClass::Retryable
            if failure.code == xpst_provider_youtube::upload::CODE_RATE_LIMITED =>
        {
            let mut metadata = serde_json::Map::new();
            metadata.insert("code".to_owned(), serde_json::json!("rate_limited"));
            metadata.insert(
                "retry_after_s".to_owned(),
                serde_json::json!(failure.retry_after.map(|delay| delay.as_secs())),
            );
            metadata.insert("status".to_owned(), serde_json::json!(429));
            ProviderOutcome::RateLimited {
                retry_after_ms: failure
                    .retry_after
                    .map(|delay| i64::try_from(delay.as_millis()).unwrap_or(i64::MAX)),
                detail,
                metadata,
            }
        }
        UploadClass::Retryable => ProviderOutcome::Failed {
            class: FailureClass::Retryable,
            code: failure.code.to_owned(),
            detail,
            metadata: failure_metadata(&failure),
            declared_retryable: true,
        },
        // A spent daily bucket is the shipped `YOUTUBE_QUOTA_EXCEEDED: Daily
        // quota limit reached` sentence (plus the `Retry-After` hint when Google
        // sent one). The driver's own message names the bucket and the number,
        // which is a better log line and a different document, so the document
        // wins here.
        UploadClass::Permanent
            if failure.code == xpst_provider_youtube::upload::CODE_QUOTA_EXCEEDED =>
        {
            let hint = failure
                .retry_after
                .map(|delay| format!(" (Retry-After: {} s)", delay.as_secs()))
                .unwrap_or_default();
            ProviderOutcome::Failed {
                class: FailureClass::Permanent,
                code: failure.code.to_owned(),
                detail: format!("YOUTUBE_QUOTA_EXCEEDED: Daily quota limit reached{hint}"),
                metadata: failure_metadata(&failure),
                // The shipped `YOUTUBE_QUOTA_EXCEEDED` result declares no
                // retryability, so the row carries neither key.
                declared_retryable: false,
            }
        }
        UploadClass::Permanent => ProviderOutcome::Failed {
            class: FailureClass::Permanent,
            code: failure.code.to_owned(),
            detail,
            metadata: failure_metadata(&failure),
            declared_retryable: false,
        },
    }
}

/// The refusal a request produces before any byte goes out.
fn refusal(code: &str, detail: impl Into<String>) -> ProviderOutcome {
    ProviderOutcome::Refused {
        code: code.to_owned(),
        detail: xpst_core::errors::truncate_error(&detail.into()),
    }
}

#[async_trait]
impl<T, K, R> DestinationPublisher for YouTubePublisher<T, K, R>
where
    T: Transport + Send + Sync,
    K: TokenSource + Send + Sync,
    R: Reconciler + Send + Sync,
{
    fn platform(&self) -> &str {
        PLATFORM
    }

    async fn publish(&self, intent: &DestinationIntent) -> ProviderOutcome {
        // ── The uploader-side content check (design §2.4) ──────────────────
        //
        // A text post is not a video this adapter can write. Refusing here
        // rather than trusting the route planner is the second check: a caller
        // that bypassed the plan still cannot publish a text post as a video.
        if intent.content_type != xpst_core::content::ContentType::Video {
            return refusal(
                "YOUTUBE_VIDEO_ONLY",
                format!(
                    "youtube publishes video; a {} post has no upload path here",
                    intent.content_type.as_str()
                ),
            );
        }
        let Some(first) = intent.media.first() else {
            return refusal(
                "YOUTUBE_MEDIA_MISSING",
                "a video post needs a media file, and this intent carries none",
            );
        };
        let path = xpst_config::expand_home(&first.path);
        let media = match FileMedia::open(&path) {
            Ok(media) => media,
            Err(error) => {
                return refusal(
                    "YOUTUBE_MEDIA_UNREADABLE",
                    format!("could not read the video at {path}: {error}"),
                )
            }
        };
        if media.total_bytes() == 0 {
            return refusal(
                "YOUTUBE_MEDIA_UNREADABLE",
                format!("the video at {path} is empty"),
            );
        }

        // ── The mode, from the probe, never guessed ────────────────────────
        //
        // The frozen intent's `mode` is the per-post `--shorts`/`--long`; when
        // it is absent the configured `youtube.video_mode` decides, and `auto`
        // means "ask the probe". An unmeasurable or ambiguous file is refused
        // with the question, never defaulted.
        // The per-post mode wins; otherwise `accounts.youtube.video_mode`
        // decides. An unknown spelling is the shipped adapter's warning-and-fall-
        // back-to-the-probe, not a failed post: `mode_from_config`'s `Err` is
        // logged by the Python uploader and the probe answers instead.
        let requested = match mode_for(intent) {
            Some(mode) => Some(mode),
            None => {
                xpst_provider_youtube::mode::mode_from_config(&self.configured_mode).unwrap_or(None)
            }
        };
        let mode = match resolve_mode(&path, requested) {
            Ok(mode) => mode,
            Err(outcome) => return *outcome,
        };

        // ── The metadata, refused rather than trimmed ──────────────────────
        let privacy = match privacy_for(intent.visibility.as_deref()) {
            Ok(privacy) => privacy,
            Err(detail) => return refusal("YOUTUBE_VISIBILITY_INVALID", detail),
        };
        let metadata = match metadata_for(&intent.caption, mode, privacy) {
            Ok(metadata) => metadata,
            Err(refusal_error) => {
                return refusal(refusal_error.code(), refusal_error.message().to_owned())
            }
        };
        let sent = metadata.clone();
        let plan = match UploadPlan::new(mode, metadata, media.total_bytes())
            .map(|plan| plan.with_media_name(&path))
        {
            Ok(plan) => plan,
            Err(error) => return refusal("YOUTUBE_PLAN_REFUSED", error.to_string()),
        };
        // Keep what the attempt is about to put on the wire, so a read-back
        // after a lost answer has something to match on.
        {
            let mut last = self
                .last_attempt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            last.metadata = plan.metadata.clone();
            last.mode = mode;
            last.bytes_submitted = media.total_bytes();
        }

        // ── The upload ─────────────────────────────────────────────────────
        let sleeper = xpst_provider_youtube::upload::SystemSleeper;
        let uploader = Uploader::new(&self.transport, &self.tokens, &sleeper)
            .with_reconciler(&self.reconciler);
        let outcome = uploader.upload(&media, &plan).await;
        match outcome {
            Ok(published) => {
                // The shipped `UploadResult.metadata` for a YouTube publish is
                // `{caption_sent, quality, tags, title, video_mode}`: the
                // uploader's own `{title, tags, video_mode}` (the title it
                // actually put on the wire — a Short carries `#Shorts`), plus
                // the two fields the upload service stamps around it — the exact
                // copy it handed over (`caption_sent`) and the quality report it
                // built before the upload (`setdefault("quality", …)`). The MCP
                // document serves the whole object verbatim.
                let mut reported = serde_json::Map::new();
                reported.insert("caption_sent".to_owned(), serde_json::json!(intent.caption));
                reported.insert("quality".to_owned(), quality_report(&path));
                reported.insert("tags".to_owned(), serde_json::json!(sent.tags));
                reported.insert("title".to_owned(), serde_json::json!(sent.title));
                reported.insert(
                    "video_mode".to_owned(),
                    serde_json::json!(published.mode.as_str()),
                );
                ProviderOutcome::Published {
                    post_id: published.video_id.clone(),
                    url: Some(published.url),
                    cid: None,
                    handle: None,
                    metadata: reported,
                }
            }
            Err(failure) => outcome_for(failure),
        }
    }

    /// Ask the channel whether the video this delivery identity names exists.
    ///
    /// YouTube mints the id, so the key alone cannot name the video: there is no
    /// read-back that is a function of the key. The honest answer is therefore
    /// `Unknown` — the destination stays blocked rather than retried blind —
    /// unless a caller supplies a reconciler, which is the seam a future
    /// `videos.list` read-back plugs into.
    ///
    /// A supplied reconciler is asked with the facts a read-back needs: the
    /// metadata the lost upload was carrying, the mode, and the bytes that went
    /// on the wire. Its verdict is the answer, mapped by
    /// [`reconcile_outcome`] — `Published` → `Found`, `NotPublished` → `Absent`,
    /// `Unknown` → `Unknown`. With no reconciler the default's own `Unknown`
    /// detail is what a caller sees, so the sentence names the real reason.
    async fn reconcile(&self, key: &DeliveryKey) -> ReconcileOutcome {
        // `platform:content_hash` → the content hash (the separator is the first
        // `:`, and a content hash never contains one).
        let content_hash = key
            .as_str()
            .split_once(':')
            .map_or_else(|| key.as_str(), |(_, hash)| hash);
        let last = self
            .last_attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let request = ReconcileRequest {
            metadata: &last.metadata,
            mode: last.mode,
            bytes_submitted: last.bytes_submitted,
            total_bytes: last.bytes_submitted,
            // No response ended the session: the answer was lost, not a 404.
            status: 0,
        };
        let verdict = self.reconciler.reconcile(&request).await;
        match verdict {
            ReconcileVerdict::Unknown { detail } => ReconcileOutcome::unknown(format!(
                "youtube mints the video id, so {content_hash} cannot be looked up from the \
                 delivery key alone; the attempt stays unconfirmed until a read-back names it \
                 ({detail})"
            )),
            other => reconcile_outcome(other),
        }
    }
}

/// Resolve the publish mode from the media probe.
///
/// `xpst-provider-youtube`'s `mode` module owns the thresholds and the refusal
/// wording; this only supplies the measurements `xpst-media` reads, so the
/// planner and the uploader cannot disagree about what a file is.
fn resolve_mode(
    path: &str,
    explicit: Option<VideoMode>,
) -> Result<VideoMode, Box<ProviderOutcome>> {
    let probe = xpst_media::specs::probe(Path::new(path));
    let (duration, width, height) = match &probe {
        Ok(probe) => (
            // ffprobe renders `format.duration` as a JSON **string**
            // (`"1.000000"`), so a `as_str` parse is the only reading that
            // works; a numeric document is accepted too, because a future
            // ffprobe may emit one.
            probe.format.duration.as_ref().and_then(|value| {
                value
                    .as_str()
                    .and_then(|raw| raw.parse::<f64>().ok())
                    .or_else(|| value.as_f64())
            }),
            probe
                .streams
                .iter()
                .find(|stream| stream.codec_type.as_deref() == Some("video"))
                .and_then(|stream| stream.width.as_ref())
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok()),
            probe
                .streams
                .iter()
                .find(|stream| stream.codec_type.as_deref() == Some("video"))
                .and_then(|stream| stream.height.as_ref())
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok()),
        ),
        Err(_) => (None, None, None),
    };
    let measurements = xpst_core::envelope::MediaMeasurements {
        duration_s: duration,
        size_bytes: std::fs::metadata(path).ok().map(|meta| meta.len()),
        width,
        height,
    };
    let file_name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_owned();
    match xpst_provider_youtube::resolve_mode(explicit, &file_name, &measurements) {
        Ok(mode) => Ok(mode),
        // Boxed: `ProviderOutcome` is a wide enum and the `Err` variant would
        // otherwise be the largest thing on this function's stack frame.
        Err(refusal) => Err(Box::new(refusal_outcome(&refusal))),
    }
}

/// The `ProviderOutcome` for a mode refusal.
fn refusal_outcome(denied: &xpst_provider_youtube::Refusal) -> ProviderOutcome {
    refusal(denied.code(), denied.message().to_owned())
}

/// The transport error a caller sees when a live publish cannot even start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    #[error("youtube: {0}")]
    Transport(String),
    #[error("youtube: {0}")]
    Credential(String),
}

/// The sentence the shipped uploader raises when no token is stored.
///
/// `_get_service_direct` raises `ValueError("YouTube credentials expired or
/// missing. Run: xpst auth youtube")`; the uploader's `except` block matches
/// `unauthorized`/`login` (neither is in that sentence), so it falls through to
/// `YOUTUBE_UPLOAD_ERROR: {truncate_error(error_msg)}`. Reproduced verbatim so
/// the document matches — a different sentence here would be a different
/// document for the same fact.
///
/// This is the **fallback** path. The engine always hands its uploaders a
/// `SessionManager`, so the live sentence comes from
/// [`credential_message`], which distinguishes three cases.
pub const NOT_CONFIGURED: &str =
    "YOUTUBE_UPLOAD_ERROR: YouTube credentials expired or missing. Run: xpst auth youtube";

/// `SessionManager.get_youtube_service`'s "never configured" sentence.
///
/// The stranger-install fix (audit 2026-09-28): a machine with no YouTube auth
/// must not be told its credentials expired when none ever existed.
pub const NOT_CONFIGURED_YET: &str =
    "YOUTUBE_UPLOAD_ERROR: YouTube is not configured yet (no stored OAuth token). Run: xpst auth youtube";

/// `SessionManager.get_youtube_service`'s "present but unusable" sentence.
///
/// Raised when the token document will not load, or when it expired and the
/// refresh failed — the two cases where a credential exists but cannot be used.
pub const EXPIRED_OR_INVALID: &str =
    "YOUTUBE_UPLOAD_ERROR: YouTube credentials expired or invalid. Run: xpst auth youtube";

/// The credential sentence for a profile, decided the way the shipped engine
/// decides it.
///
/// `document` is the stored token (the encrypted entry or the token file, as
/// `youtube_token_document` resolves it) and `token_path` is the file the config
/// names. The three branches are `SessionManager.get_youtube_service`'s:
///
/// * nothing stored and no file → [`NOT_CONFIGURED_YET`];
/// * a document that is present but carries no usable access token and no
///   refresh token → [`EXPIRED_OR_INVALID`];
/// * otherwise the caller has a credential and this function is not asked.
///
/// A document that is present but unparseable reaches here as `None` with the
/// file on disk, which is the "will not load" branch — `EXPIRED_OR_INVALID`.
#[must_use]
pub fn credential_message(document: Option<&serde_json::Value>, token_path: &str) -> String {
    let had_token = document.is_some() || std::path::Path::new(token_path).is_file();
    if !had_token {
        return NOT_CONFIGURED_YET.to_owned();
    }
    let usable = document.is_some_and(|value| {
        let token = value
            .get("token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let refresh = value
            .get("refresh_token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        !token.trim().is_empty() || !refresh.trim().is_empty()
    });
    if usable {
        // A usable document means the adapter is built and the failure (if any)
        // comes from the provider, not from the credential.
        NOT_CONFIGURED.to_owned()
    } else {
        EXPIRED_OR_INVALID.to_owned()
    }
}

/// Build the live adapter for a configured account.
///
/// `token` is the access token the credential store holds (the shipped engine
/// keeps `youtube_token.json` / the encrypted `youtube_token` entry). Nothing
/// here dials: `HttpTransport::live` builds a client and the first request
/// happens on the first publish.
pub fn live_publisher(
    token: &str,
) -> Result<
    YouTubePublisher<
        xpst_provider_youtube::HttpTransport<xpst_provider::http::ReqwestAdapter>,
        FixedToken,
    >,
    AdapterError,
> {
    if token.trim().is_empty() {
        return Err(AdapterError::Credential(NOT_CONFIGURED.to_owned()));
    }
    let transport = xpst_provider_youtube::HttpTransport::live()
        .map_err(|error| AdapterError::Transport(error.to_string()))?;
    Ok(YouTubePublisher::new(transport, FixedToken::new(token)))
}

/// The scopes the shipped uploader asks for (`YouTubeUploader.SCOPES`).
pub const SCOPES: [&str; 3] = [
    "https://www.googleapis.com/auth/youtube.upload",
    "https://www.googleapis.com/auth/youtube.readonly",
    "https://www.googleapis.com/auth/youtube.force-ssl",
];

/// The live adapter for a stored `google.oauth2.credentials` document.
///
/// The shipped engine refreshes an expired access token before it uploads
/// (`YouTubeUploader._get_service_direct`: `if not creds or not creds.valid: …
/// creds.refresh(Request())`), and a Rust post that handed the stored bearer to
/// a fixed source would work only while that token was unexpired — then report
/// `YOUTUBE_AUTH_EXPIRED` where Python refreshes and publishes.
///
/// So the live path builds `yup-oauth2`'s authorized-user authenticator from the
/// same document (`client_id`, `client_secret`, `refresh_token`) and wraps it in
/// [`xpst_provider_youtube::GoogleTokenSource`], which returns the cached token
/// while it is valid and performs the refresh grant itself when it is not. The
/// refresh is the crate's job, not ours — that is the whole point of the licence
/// decision.
///
/// A document with no `refresh_token` (or no client pair) cannot be refreshed;
/// it falls back to the stored bearer, which is what a caller with a
/// short-lived token in hand has. Nothing here dials: the authenticator is built
/// lazily and the first request happens on the first publish.
pub fn live_publisher_refreshing(
    document: &serde_json::Value,
) -> Result<Box<dyn DestinationPublisher>, AdapterError> {
    live_publisher_refreshing_with_mode(document, "auto")
}

/// [`live_publisher_refreshing`] with `accounts.youtube.video_mode` applied.
///
/// `auto` asks the probe; `shorts`/`long` are the operator's standing choice and
/// reach the adapter, so a file the probe cannot measure is published with the
/// configured mode instead of being refused with `YOUTUBE_MODE_UNMEASURABLE`.
pub fn live_publisher_refreshing_with_mode(
    document: &serde_json::Value,
    configured_mode: &str,
) -> Result<Box<dyn DestinationPublisher>, AdapterError> {
    let token = document
        .get("token")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let refresh_token = document
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if token.trim().is_empty() && refresh_token.trim().is_empty() {
        return Err(AdapterError::Credential(NOT_CONFIGURED.to_owned()));
    }
    let transport = xpst_provider_youtube::HttpTransport::live()
        .map_err(|error| AdapterError::Transport(error.to_string()))?;
    // The authenticator is built on a private current-thread runtime: it is a
    // constructor (no request is sent), and the live surfaces are synchronous
    // here. The refresh itself happens later, inside the publish's own runtime.
    //
    // `block_in_place` when a runtime is already running (the MCP handler
    // dispatches from inside one), so the nested runtime is legal there too.
    let build = || -> Result<_, AdapterError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                AdapterError::Transport(format!("no runtime for the token source: {error}"))
            })?;
        runtime
            .block_on(xpst_provider_youtube::token::refreshing_source(
                document, &SCOPES,
            ))
            .map_err(|error| AdapterError::Credential(error.to_string()))
    };
    let source = match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(build),
        Err(_) => build(),
    };
    match source {
        Ok(Some(source)) => Ok(Box::new(
            YouTubePublisher::new(transport, source).with_configured_mode(configured_mode),
        )),
        // Nothing to refresh with: the stored bearer is the only
        // credential — and if there is no stored bearer either, that is a
        // missing credential, not a token source that would send
        // `Authorization: Bearer ` (H-06: the empty-token fallback is gone).
        Ok(None) if token.trim().is_empty() => {
            Err(AdapterError::Credential(EXPIRED_OR_INVALID.to_owned()))
        }
        Ok(None) => Ok(Box::new(
            YouTubePublisher::new(transport, FixedToken::new(token))
                .with_configured_mode(configured_mode),
        )),
        Err(error) => Err(error),
    }
}

/// Known-id delete wiring (C10b): the provider delete call the surfaces
/// reach through [`crate::delete::LiveDeleter`].
impl<T, K, R> YouTubePublisher<T, K, R>
where
    T: xpst_provider_youtube::Transport,
    K: xpst_provider_youtube::TokenSource,
{
    /// Delete one known video id. The provider outcome is returned
    /// verbatim: `Deleted { already_absent }` or `Pending` — never a
    /// fabricated success.
    pub async fn delete_known_id(&self, post_id: &str) -> xpst_provider_youtube::DeleteOutcome {
        xpst_provider_youtube::delete_video(&self.transport, &self.tokens, post_id).await
    }
}

/// Build the live deleter for a configured YouTube account from its token
/// document (C10b). Mirrors [`live_publisher_refreshing_with_mode`]'s
/// credential logic exactly — refreshing source when the document can
/// refresh, the stored bearer token otherwise — but returns the concrete
/// publisher as a [`crate::delete::LiveDeleter`] so the delete half, which
/// the pipeline trait does not carry, stays reachable.
pub fn live_deleter(
    document: &serde_json::Value,
) -> Result<Box<dyn crate::delete::LiveDeleter>, AdapterError> {
    let token = document
        .get("token")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let refresh_token = document
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if token.trim().is_empty() && refresh_token.trim().is_empty() {
        return Err(AdapterError::Credential(NOT_CONFIGURED.to_owned()));
    }
    let transport = xpst_provider_youtube::HttpTransport::live()
        .map_err(|error| AdapterError::Transport(error.to_string()))?;
    let build = || -> Result<_, AdapterError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                AdapterError::Transport(format!("no runtime for the token source: {error}"))
            })?;
        runtime
            .block_on(xpst_provider_youtube::token::refreshing_source(
                document, &SCOPES,
            ))
            .map_err(|error| AdapterError::Credential(error.to_string()))
    };
    let source = match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(build),
        Err(_) => build(),
    };
    match source {
        Ok(Some(source)) => Ok(Box::new(YouTubePublisher::new(transport, source))
            as Box<dyn crate::delete::LiveDeleter>),
        Ok(None) if token.trim().is_empty() => {
            Err(AdapterError::Credential(EXPIRED_OR_INVALID.to_owned()))
        }
        Ok(None) => Ok(
            Box::new(YouTubePublisher::new(transport, FixedToken::new(token)))
                as Box<dyn crate::delete::LiveDeleter>,
        ),
        Err(error) => Err(error),
    }
}

/// A `Transport` that answers from a script, for the behaviour proof.
///
/// It validates every canned response against the upload path's documented
/// shapes (`xpst_provider_youtube::shapes`), so a fake that answers the initiate
/// call with a JSON body — or a 308 with one — fails as a contradiction between
/// the test and Google's protocol rather than passing quietly.
#[derive(Default, Clone)]
pub struct ScriptedTransport {
    /// Shared with every clone, so the adapter the pipeline holds and the handle
    /// the test keeps are the same transport — which is what makes "how many
    /// requests were sent" readable after a publish.
    requests: std::sync::Arc<std::sync::Mutex<Vec<HttpRequest>>>,
    script: std::sync::Arc<
        std::sync::Mutex<std::collections::VecDeque<Result<HttpResponse, TransportError>>>,
    >,
}

impl ScriptedTransport {
    /// Answer from `steps`, in order.
    #[must_use]
    pub fn scripted(steps: Vec<Result<HttpResponse, TransportError>>) -> Self {
        Self {
            requests: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            script: std::sync::Arc::new(std::sync::Mutex::new(steps.into())),
        }
    }

    /// Every request the driver sent, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<HttpRequest> {
        self.requests
            .lock()
            .expect("scripted transport lock")
            .clone()
    }

    /// How many requests were sent.
    #[must_use]
    pub fn count(&self) -> usize {
        self.requests.lock().expect("scripted transport lock").len()
    }
}

impl Transport for ScriptedTransport {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl std::future::Future<Output = Result<HttpResponse, TransportError>> + Send {
        let next = {
            self.requests
                .lock()
                .expect("scripted transport lock")
                .push(request.clone());
            self.script
                .lock()
                .expect("scripted transport script lock")
                .pop_front()
                .unwrap_or_else(|| {
                    Err(TransportError::fatal(
                        "the scripted transport had no response scripted",
                    ))
                })
        };
        async move {
            if let Ok(response) = &next {
                validate_shape(&request, response);
            }
            next
        }
    }
}

/// Check a canned response against the upload path's documented shape.
///
/// The initiate call is `200` with no body (the session URI is a header) and a
/// chunk is `308` with no body; a fake that answers either with JSON is testing
/// a protocol Google does not implement.
fn validate_shape(request: &HttpRequest, response: &HttpResponse) {
    let is_initiate = request.url.contains("uploadType=resumable");
    // A finalise carries `Content-Range: bytes */{total}`; a chunk carries a
    // byte range. They share a URL and differ only in that header, so the
    // registry names them separately.
    let is_finalise = request
        .header("Content-Range")
        .is_some_and(|value| value.trim_start().starts_with("bytes */"));
    let shape = if is_initiate {
        xpst_provider::shape_for(
            xpst_provider_youtube::shapes::NO_BODY_RESPONSES,
            "videos.insert?uploadType=resumable (initiate)",
        )
    } else if is_finalise {
        xpst_provider::shape_for(
            xpst_provider_youtube::shapes::NO_BODY_RESPONSES,
            "upload session PUT (finalise)",
        )
    } else {
        xpst_provider::shape_for(
            xpst_provider_youtube::shapes::NO_BODY_RESPONSES,
            "upload session PUT (resume)",
        )
    };
    if let Some(shape) = shape {
        if let Err(violation) = shape.accepts(response.status, &response.body) {
            panic!("{violation}\n  request: {request:?}");
        }
    }
}

/// The reconcile verdict a caller's read-back produced, as the pipeline's
/// answer.
#[must_use]
pub fn reconcile_outcome(verdict: ReconcileVerdict) -> ReconcileOutcome {
    match verdict {
        ReconcileVerdict::Published { video_id } => ReconcileOutcome::Found {
            post_id: video_id,
            url: None,
        },
        ReconcileVerdict::NotPublished => ReconcileOutcome::Absent,
        ReconcileVerdict::Unknown { detail } => ReconcileOutcome::unknown(detail),
    }
}

#[cfg(test)]
mod file_media_tests {
    use super::FileMedia;
    use xpst_provider_youtube::transport::MediaSource;

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("tokio runtime")
            .block_on(future)
    }

    #[test]
    fn held_fd_reads_exact_ranges_and_rejects_short_reads() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("xpst-filemedia-test-{}.bin", std::process::id()));
        let bytes: Vec<u8> = (0u32..10_000).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).expect("write fixture");
        let media = FileMedia::open(&path).expect("open fixture");
        assert_eq!(media.total_bytes(), bytes.len() as u64);
        let middle = block_on(media.read_range(4_000, 2_500)).expect("range read");
        assert_eq!(middle, bytes[4_000..6_500]);
        let tail = block_on(media.read_range(9_999, 1)).expect("tail read");
        assert_eq!(tail, bytes[9_999..]);
        // Past the end the read must fail, not return a short buffer the
        // driver would mistake for a chunk.
        assert!(block_on(media.read_range(9_999, 2)).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
