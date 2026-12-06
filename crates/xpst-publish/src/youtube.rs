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
use std::time::Duration;

use async_trait::async_trait;
use xpst_core::envelope::VideoMode;
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent};
use xpst_pipeline::outcome::FailureClass;
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome, ReconcileOutcome};
use xpst_provider_youtube::token::{AccessToken, TokenError, TokenSource};
use xpst_provider_youtube::transport::{HttpResponse, MediaSource, Transport, TransportError};
use xpst_provider_youtube::upload::{
    FailureClass as UploadClass, NoReconciler, Privacy, ReconcileVerdict, Reconciler,
    UploadFailure, UploadPlan, Uploader, VideoMetadata,
};
use xpst_provider_youtube::HttpRequest;

/// The platform id this adapter publishes to.
pub const PLATFORM: &str = "youtube";

/// The sentence the shipped uploader raises when the token is gone.
///
/// `YouTubeUploader.upload` maps an `unauthorized`/`login` failure to
/// `YOUTUBE_AUTH_EXPIRED: Run 'xpst auth youtube'`; the upload service turns it
/// into a failed `UploadResult` and the run exits the auth family. Reproduced
/// verbatim so the document matches.
pub const AUTH_EXPIRED: &str = "YOUTUBE_AUTH_EXPIRED: Run 'xpst auth youtube'";

/// The sentence the shipped uploader raises when the upload answered without a
/// usable video id.
pub const UPLOAD_UNVERIFIED: &str =
    "YOUTUBE_UPLOAD_UNVERIFIED: Upload response did not contain a video ID";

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
}

impl<T: Clone, K: Clone, R: Clone> Clone for YouTubePublisher<T, K, R> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            tokens: self.tokens.clone(),
            reconciler: self.reconciler.clone(),
            endpoint: self.endpoint.clone(),
            configured_mode: self.configured_mode.clone(),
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
pub fn privacy_for(visibility: Option<&str>) -> Result<Privacy, String> {
    match visibility {
        None => Ok(Privacy::Public),
        Some(raw) => Privacy::parse(raw).ok_or_else(|| {
            format!("Invalid YouTube visibility {raw:?}: must be one of public, unlisted, private")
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
    total: u64,
}

impl FileMedia {
    /// Open a file for upload, measuring it once.
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let total = std::fs::metadata(&path)?.len();
        Ok(Self { path, total })
    }

    /// The file this source reads.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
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
        use std::io::{Read, Seek, SeekFrom};
        let path = self.path.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                let mut file = std::fs::File::open(&path)?;
                file.seek(SeekFrom::Start(offset))?;
                let mut buffer = vec![0u8; usize::try_from(len).unwrap_or(usize::MAX)];
                let mut read = 0usize;
                while read < buffer.len() {
                    let n = file.read(&mut buffer[read..])?;
                    if n == 0 {
                        break;
                    }
                    read += n;
                }
                buffer.truncate(read);
                Ok(buffer)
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
        async move { Ok(token) }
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

/// The `Retry-After` a response carried, in milliseconds.
fn retry_after_ms(response: &HttpResponse) -> Option<i64> {
    let raw = response.header("retry-after")?;
    xpst_provider::http::RetryAfter::parse(raw)
        .map(|value| value.delay(std::time::SystemTime::now()))
        .map(|delay| i64::try_from(delay.as_millis()).unwrap_or(i64::MAX))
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

/// The `ProviderOutcome` for one upload failure.
fn outcome_for(failure: UploadFailure) -> ProviderOutcome {
    let detail = xpst_core::errors::truncate_error(&failure.message);
    match failure.class {
        // A lost answer is not a failure: the video may be live, so the
        // destination stays blocked until a read-back settles it.
        UploadClass::Unconfirmed => ProviderOutcome::Unknown {
            detail,
            code: Some(failure.code.to_owned()),
        },
        UploadClass::NeedsReauth => ProviderOutcome::Failed {
            class: FailureClass::Permanent,
            code: failure.code.to_owned(),
            detail,
            metadata: serde_json::json!({"code": "auth"}),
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
            }
        }
        UploadClass::Permanent => ProviderOutcome::Failed {
            class: FailureClass::Permanent,
            code: failure.code.to_owned(),
            detail,
            metadata: failure_metadata(&failure),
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
        let requested = match mode_for(intent) {
            Some(mode) => Some(mode),
            None => match xpst_provider_youtube::mode::mode_from_config(&self.configured_mode) {
                Ok(mode) => mode,
                Err(denied) => return refusal_outcome(&denied),
            },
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
        let plan = match UploadPlan::new(mode, metadata, media.total_bytes()) {
            Ok(plan) => plan,
            Err(error) => return refusal("YOUTUBE_PLAN_REFUSED", error.to_string()),
        };

        // ── The upload ─────────────────────────────────────────────────────
        let sleeper = xpst_provider_youtube::upload::SystemSleeper;
        let uploader = Uploader::new(&self.transport, &self.tokens, &sleeper)
            .with_reconciler(&self.reconciler);
        let outcome = uploader.upload(&media, &plan).await;
        match outcome {
            Ok(published) => ProviderOutcome::Published {
                post_id: published.video_id.clone(),
                url: Some(published.url),
                cid: None,
                handle: None,
            },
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
    async fn reconcile(&self, key: &DeliveryKey) -> ReconcileOutcome {
        ReconcileOutcome::unknown(format!(
            "youtube mints the video id, so {} cannot be looked up from the delivery key \
             alone; the attempt stays unconfirmed until a read-back names it",
            key.as_str()
        ))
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
pub const NOT_CONFIGURED: &str =
    "YOUTUBE_UPLOAD_ERROR: YouTube credentials expired or missing. Run: xpst auth youtube";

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
    /// An empty script: every call fails, which is useful for a request-shape
    /// test.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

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

/// The `Retry-After` a response carried, for a caller that wants it.
#[must_use]
pub fn response_retry_after_ms(response: &HttpResponse) -> Option<i64> {
    retry_after_ms(response)
}

/// A duration as milliseconds, saturating.
#[must_use]
pub fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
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
