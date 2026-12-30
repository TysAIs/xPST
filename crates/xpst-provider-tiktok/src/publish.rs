//! The TikTok Content Posting API v2 sequence: creator info → init → upload →
//! status, plus the inbox-draft upload.
//!
//! # The endpoints
//!
//! * `POST /v2/post/publish/creator_info/query/` — the privacy levels this
//!   client+creator may post with (`data.privacy_level_options`). Consulted
//!   **before** init. A requested privacy level that is not offered is a
//!   refusal with zero publish attempts, never a silent downgrade; a post that
//!   requested nothing uses `PUBLIC_TO_EVERYONE` when offered, else
//!   `SELF_ONLY` when offered, else the first sorted offered level.
//! * `POST /v2/post/publish/video/init/` — Direct Post init: `post_info`
//!   (`title`, `privacy_level`, `disable_duet`, `disable_comment`,
//!   `disable_stitch`) and `source_info` (`source: FILE_UPLOAD`, `video_size`,
//!   `chunk_size`, `total_chunk_count`) → `data.publish_id` +
//!   `data.upload_url`.
//! * `PUT <upload_url>` — the video bytes, `Content-Range` chunked per
//!   [`limits::ChunkPlan`].
//! * `POST /v2/post/publish/status/fetch/` — `{publish_id}` → status. Polled
//!   with a bounded backoff ladder; a poll that runs out of budget is
//!   [`PublishError::Unconfirmed`] carrying the `publish_id`, because the
//!   publish may still complete.
//! * `POST /v2/post/publish/video/upload/?draft=true&upload_mode=FILE_UPLOAD` —
//!   the inbox draft (`video.upload` scope): same upload, no publish. The
//!   result is honestly pending with the `publish_id` — never reported as
//!   posted.
//! * `GET /v2/user/info/?fields=…` — identity/followers (Display API).
//!
//! # Delete is refused, not invented
//!
//! The Content Posting API has no delete endpoint (verified August 2026 in the
//! Python reference's docstring). The Python uploader deletes through the
//! `www.tiktok.com` web session (a cookie jar) or the browser publisher; this
//! crate has no browser automation and no cookie transport, so
//! [`Publisher::delete`] returns `DeleteOutcome::Unsupported` with
//! `TIKTOK_DELETE_UNSUPPORTED` and sends nothing.
//!
//! # A lost answer after init is `Unconfirmed`
//!
//! `video/init` creates the publish container and returns its `publish_id`.
//! From that moment the publish exists on TikTok's side: a lost answer to the
//! upload `PUT` or to the status poll may leave a post behind. That is
//! [`PublishError::Unconfirmed`], carrying the `publish_id`, the `Operation`
//! that was in flight (`PublishVideo` for Direct Post, `UploadDraft` for an
//! inbox draft — the message names `video/init/` or `video/upload/` and never
//! claims a draft publishes) and the `status/fetch` read-back, and
//! [`Publisher::reconcile`] settles it before anything is retried. A lost
//! answer to `video/init` itself has no `publish_id` to reconcile against and
//! cannot have published anything (no bytes were sent), so it is a plain
//! [`PublishError::Transport`].

use std::fmt;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use xpst_provider::contract::{DeleteReport, ReconcileOutcome};
use xpst_provider::{Candidate, CandidateKind, Operation, Platform, Reconciliation, Unconfirmed};

use crate::classify::{self, head, ResponseOutcome};
use crate::error::{PublishError, Refusal, Stage};
use crate::limits;
use crate::media::{MediaMeasurements, MediaSource};
use crate::transport::{HttpRequest, Transport};
use crate::visibility::{self, Route, VisibilityReceipt};

/// The Content Posting API base URL.
///
/// Mirrors `src/xpst/platforms/tiktok.py::TIKTOK_API_BASE`.
pub const TIKTOK_API_BASE: &str = "https://open.tiktokapis.com";

/// The Content-Type every JSON call sends.
///
/// Mirrors the Python reference's `"application/json; charset=UTF-8"`.
pub const JSON_CONTENT_TYPE: &str = "application/json; charset=UTF-8";

/// The fields requested from `GET /v2/user/info/` for identity/health.
///
/// Mirrors `TikTokUploader.check_health`'s `fields` parameter.
pub const IDENTITY_FIELDS: &str = "open_id,display_name,follower_count";

/// The fields requested from `GET /v2/user/info/` for the follower count.
///
/// Mirrors `TikTokUploader.get_followers`'s `fields` parameter.
pub const FOLLOWER_FIELDS: &str = "follower_count";

/// Where the Content Posting API endpoints live. Injectable so a test — or a
/// later redirect through a proxy — never has to rewrite URLs by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// `https://open.tiktokapis.com`.
    pub api: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            api: TIKTOK_API_BASE.to_string(),
        }
    }
}

impl Endpoints {
    fn creator_info(&self) -> String {
        format!("{}/v2/post/publish/creator_info/query/", self.api)
    }

    fn video_init(&self) -> String {
        format!("{}/v2/post/publish/video/init/", self.api)
    }

    fn video_upload(&self) -> String {
        format!("{}/v2/post/publish/video/upload/", self.api)
    }

    fn status_fetch(&self) -> String {
        format!("{}/v2/post/publish/status/fetch/", self.api)
    }

    fn user_info(&self) -> String {
        format!("{}/v2/user/info/", self.api)
    }
}

/// What the caller must already have: a TikTok access token with
/// `video.publish` (Direct Post) or `video.upload` (inbox draft).
///
/// `Debug` is hand-written (`H-07`): the token is a bearer credential, and a
/// derived `Debug` prints it into every log line, panic message and test
/// failure that formats a `Credentials`.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_token: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .finish()
    }
}

impl Credentials {
    pub fn new(access_token: impl Into<String>) -> Self {
        Self {
            access_token: access_token.into(),
        }
    }

    /// Whether a token is present, so a caller can refuse before dialling.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.access_token.trim().is_empty()
    }
}

/// The clock the sequence reads and sleeps on.
///
/// A seam, not a convenience: it is what lets the status-timeout test prove the
/// five-minute bound in milliseconds instead of five real minutes, and it keeps
/// the poll policy honest about *elapsed* time rather than about how many times
/// a loop happened to run.
///
/// `sleep_ms` is async and takes `&self`, so the real implementation is a
/// cancellable `tokio::time::sleep` and a fake can record sleeps behind interior
/// mutability.
pub trait Clock: Send + Sync {
    /// Monotonic milliseconds since this clock was created.
    fn now_ms(&self) -> u64;
    /// Sleep, advancing [`Clock::now_ms`] by at least `millis`.
    fn sleep_ms(&self, millis: u64) -> impl std::future::Future<Output = ()> + Send;
}

/// The real clock, used by the engine.
#[derive(Debug)]
pub struct SystemClock {
    started: Instant,
}

impl SystemClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    async fn sleep_ms(&self, millis: u64) {
        // Cancellable: dropping the future (a `SIGINT`, a `select!` arm, a
        // `tokio::time::timeout`) ends the wait immediately instead of pinning a
        // thread for the rest of the interval.
        tokio::time::sleep(Duration::from_millis(millis)).await;
    }
}

/// How long to wait for processing, and how the wait grows.
///
/// The ladder: the first delay is [`limits::POLL_FIRST_DELAY_MS`] (5 s, the
/// cadence TikTok's Track Post Status guide recommends), each subsequent delay
/// doubles, and the interval is capped at [`limits::POLL_MAX_INTERVAL_MS`]
/// (60 s). The total budget is [`limits::POLL_MAX_TOTAL_MS`] (5 minutes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollPolicy {
    /// Delay before the second status check.
    pub first_delay_ms: u64,
    /// Largest delay between checks.
    pub max_interval_ms: u64,
    /// Hard ceiling on elapsed time, sleeps included.
    pub max_total_ms: u64,
}

impl Default for PollPolicy {
    fn default() -> Self {
        Self {
            first_delay_ms: limits::POLL_FIRST_DELAY_MS,
            max_interval_ms: limits::POLL_MAX_INTERVAL_MS,
            max_total_ms: limits::POLL_MAX_TOTAL_MS,
        }
    }
}

impl PollPolicy {
    /// The delay after `delay` has already been waited once.
    #[must_use]
    pub fn next_delay(self, delay_ms: u64) -> u64 {
        delay_ms.saturating_mul(2).min(self.max_interval_ms)
    }
}

/// Behaviour knobs that are not provider limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Policy {
    pub poll: PollPolicy,
}

/// What the caller wants published to TikTok.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishRequest {
    /// The video file. `FILE_UPLOAD` only: a public URL is refused at preflight.
    pub source: MediaSource,
    /// What the caller measured. Absent measurements are not enforced.
    pub measurements: MediaMeasurements,
    /// The caption. Refused past 2,200 characters; the `post_info.title` is its
    /// first 150 characters.
    pub caption: String,
    /// The requested visibility (`public` / `private`), or `None` for the
    /// creator_info default. `unlisted` is refused by name.
    pub visibility: Option<String>,
}

impl PublishRequest {
    /// A request with no visibility preference.
    #[must_use]
    pub fn new(source: MediaSource, caption: impl Into<String>) -> Self {
        Self {
            source,
            measurements: MediaMeasurements::default(),
            caption: caption.into(),
            visibility: None,
        }
    }

    /// Set the requested visibility.
    #[must_use]
    pub fn with_visibility(mut self, visibility: impl Into<String>) -> Self {
        self.visibility = Some(visibility.into());
        self
    }

    /// Set the measurements.
    #[must_use]
    pub fn with_measurements(mut self, measurements: MediaMeasurements) -> Self {
        self.measurements = measurements;
        self
    }
}

/// What a successful Direct Post produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReceipt {
    /// The `publish_id` the init call returned — the handle `status/fetch`
    /// reads back.
    pub publish_id: String,
    /// The published post id, when TikTok returned one.
    pub post_id: Option<String>,
    /// The public URL, when TikTok returned one.
    pub post_url: Option<String>,
    /// The privacy level the init call actually sent.
    pub privacy_level: String,
    /// The final status token (`PUBLISH_COMPLETE`, `SUCCESS`, …).
    pub status: String,
    /// The visibility receipt: the level that was used, and for whom.
    pub visibility: VisibilityReceipt,
}

/// What an inbox-draft upload produced.
///
/// A draft is **not** a published post: the creator finishes it in the TikTok
/// app. The receipt says so in its type — there is no `post_id` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftReceipt {
    /// The `publish_id` of the draft.
    pub publish_id: String,
    /// Always `DRAFT_UPLOADED` — the Python reference's metadata token.
    pub status: &'static str,
    /// The sentence a surface shows: "Draft delivered to TikTok — finish in
    /// the app".
    pub message: &'static str,
}

/// The message an inbox-draft upload reports.
pub const DRAFT_PENDING_MESSAGE: &str = "Draft delivered to TikTok — finish in the app";

/// The TikTok account identity, from `GET /v2/user/info/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub open_id: String,
    pub display_name: String,
    pub follower_count: u64,
}

/// The state of one publish, from `POST /v2/post/publish/status/fetch/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishStatus {
    /// Still processing (`PROCESSING_UPLOAD`, `PROCESSING_DOWNLOAD`,
    /// `SEND_TO_CDN`, `SEND_TO_REVIEW`, `PROCESSING`, `PENDING`, `QUEUED`,
    /// `PUBLISHING`, or an unrecognised token).
    Processing { raw: String },
    /// Published (`SUCCESS`, `PUBLISH_COMPLETE`, `PUBLISHED`, `COMPLETED`).
    Published {
        /// The raw status token TikTok returned, verbatim (`SUCCESS`,
        /// `PUBLISH_COMPLETE`, `PUBLISHED`, `COMPLETED`) — never normalised.
        status: String,
        post_id: Option<String>,
        post_url: Option<String>,
    },
    /// Terminal failure (`FAIL`, `FAILED`, `ERROR`).
    Failed { detail: String },
}

/// The status tokens the Python reference treats as processing.
///
/// Mirrors `_TIKTOK_PROCESSING_STATUSES` in `src/xpst/platforms/tiktok.py`.
pub const PROCESSING_STATUSES: [&str; 8] = [
    "PROCESSING_UPLOAD",
    "PROCESSING_DOWNLOAD",
    "SEND_TO_CDN",
    "SEND_TO_REVIEW",
    "PROCESSING",
    "PENDING",
    "QUEUED",
    "PUBLISHING",
];

/// The status tokens the Python reference treats as published.
///
/// Mirrors `_TIKTOK_PUBLISHED_STATUSES`.
pub const PUBLISHED_STATUSES: [&str; 4] = ["SUCCESS", "PUBLISH_COMPLETE", "PUBLISHED", "COMPLETED"];

/// The status tokens the Python reference treats as terminal failure.
///
/// Mirrors `_TIKTOK_FAILED_STATUSES`.
pub const FAILED_STATUSES: [&str; 3] = ["FAIL", "FAILED", "ERROR"];

/// The sequence itself.
///
/// Holds shared references, so one publisher can be used from several tasks and
/// every method takes `&self`. The transport is `&'a` rather than owned because
/// the caller (an adapter) owns it and may reuse it.
pub struct Publisher<'a, T: Transport, C: Clock> {
    transport: &'a T,
    clock: &'a C,
    credentials: &'a Credentials,
    endpoints: Endpoints,
    policy: Policy,
}

impl<'a, T: Transport, C: Clock> Publisher<'a, T, C> {
    pub fn new(transport: &'a T, clock: &'a C, credentials: &'a Credentials) -> Self {
        Self {
            transport,
            clock,
            credentials,
            endpoints: Endpoints::default(),
            policy: Policy::default(),
        }
    }

    #[must_use]
    pub fn with_endpoints(mut self, endpoints: Endpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    #[must_use]
    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    /// Everything that can be decided without a request.
    ///
    /// Public so the preflight surfaces can answer "would this publish?" with the
    /// same code path the publisher uses. A `Refusal` here guarantees no request
    /// was made.
    pub fn preflight(&self, request: &PublishRequest) -> Result<(), Refusal> {
        self.preflight_common(request)?;
        // The Direct Post route's own visibility table: `unlisted` has no
        // TikTok level, and an unknown level is refused by name.
        if let Some(refusal) = visibility_refusal(request.visibility.as_deref(), Route::Api) {
            return Err(refusal);
        }
        Ok(())
    }

    /// The preflight shared by Direct Post and the inbox draft.
    fn preflight_common(&self, request: &PublishRequest) -> Result<(), Refusal> {
        if !self.credentials.is_complete() {
            return Err(Self::not_configured());
        }
        if let Some(refusal) = limits::caption_violation(&request.caption) {
            return Err(refusal);
        }
        if let Some(refusal) = limits::media_missing_violation(&request.source) {
            return Err(refusal);
        }
        if let Some(refusal) = public_url_refusal(&request.source) {
            return Err(refusal);
        }
        if let Some(refusal) =
            limits::video_violation(request.source.local_path(), &request.measurements)
        {
            return Err(refusal);
        }
        Ok(())
    }

    /// The refusal for a missing access token — one sentence shared by every
    /// entry point, so `preflight`, `identity`, `delete` and `reconcile` all
    /// refuse identically *before* anything is dialled.
    fn not_configured() -> Refusal {
        Refusal::new(
            "TIKTOK_NOT_CONFIGURED",
            "TIKTOK_NOT_CONFIGURED: no Content Posting API credentials are configured. TikTok \
             remains usable as a DOWNLOAD SOURCE without them (see `xpst health` — role: \
             source). Posting requires an approved TikTok developer app: set \
             client_key/client_secret, then access_token/refresh_token, or run: xpst auth tiktok",
        )
    }

    /// `POST /v2/post/publish/creator_info/query/` — the privacy levels this
    /// client+creator may post with, or `None` when the probe failed.
    ///
    /// Fail-open by design, exactly as the Python reference: any error (missing
    /// scope, timeout, malformed body) returns `None`, meaning "unknown",
    /// because a broken pre-check must not block posting outright. A successful
    /// answer with no options is also `None`.
    pub async fn privacy_options(&self) -> Option<Vec<String>> {
        if !self.credentials.is_complete() {
            return None;
        }
        // The Python reference sends only the Authorization header here: the
        // creator_info call has no body, so no Content-Type is stated.
        let request = HttpRequest::post_json(
            self.endpoints.creator_info(),
            Vec::new(),
            self.auth_headers(),
            Vec::new(),
        );
        let response = self.transport.send(&request).await.ok()?;
        if !response.is_success() {
            return None;
        }
        let value: Value = serde_json::from_str(&response.body).ok()?;
        let options = value
            .get("data")
            .and_then(|data| data.get("privacy_level_options"))
            .and_then(Value::as_array)?;
        let mut values: Vec<String> = Vec::new();
        for option in options {
            let level = match option {
                Value::String(text) => Some(text.clone()),
                Value::Object(map) => map
                    .get("privacy_level")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                _ => None,
            };
            if let Some(level) = level {
                if !level.is_empty() && !values.contains(&level) {
                    values.push(level);
                }
            }
        }
        if values.is_empty() {
            return None;
        }
        values.sort();
        Some(values)
    }

    /// The level for a post that requested nothing — the Python reference's
    /// `_default_privacy_level`.
    ///
    /// Public whenever the client may use it. Only a CONFIRMED unaudited answer
    /// downgrades: `PUBLIC_TO_EVERYONE` when offered (or when the probe failed
    /// open), else `SELF_ONLY` when offered, else the first sorted offered
    /// level.
    #[must_use]
    pub fn default_privacy_level(offered: Option<&[String]>) -> String {
        let default = "PUBLIC_TO_EVERYONE";
        let Some(offered) = offered else {
            return default.to_string();
        };
        if offered.is_empty() || offered.iter().any(|level| level == default) {
            return default.to_string();
        }
        if offered.iter().any(|level| level == "SELF_ONLY") {
            return "SELF_ONLY".to_string();
        }
        let mut sorted = offered.to_vec();
        sorted.sort();
        sorted
            .first()
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    /// Publish a video by Direct Post, refusing locally when the request cannot
    /// succeed.
    ///
    /// The sequence: preflight → `creator_info/query` → resolve the privacy
    /// level (refusing an unoffered requested level with zero publish attempts)
    /// → `video/init` → chunked `PUT` → bounded `status/fetch` poll.
    pub async fn publish(&self, request: PublishRequest) -> Result<PublishReceipt, PublishError> {
        self.preflight(&request)?;

        let offered = self.privacy_options().await;
        let privacy_level =
            self.resolve_privacy_level(request.visibility.as_deref(), offered.as_deref())?;

        let file_size = match &request.source {
            MediaSource::LocalFile(path) => std::fs::metadata(path)
                .map_err(|error| PublishError::MediaIo {
                    detail: format!("could not stat {}: {error}", path.display()),
                })?
                .len(),
            MediaSource::PublicUrl(_) => {
                return Err(public_url_refusal(&request.source)
                    .map(PublishError::Refused)
                    .unwrap_or_else(|| {
                        PublishError::Refused(Refusal::new(
                            "tiktok.media.needs_local_file",
                            "TikTok FILE_UPLOAD needs a local file.",
                        ))
                    }))
            }
        };
        let plan = limits::ChunkPlan::for_size(file_size).ok_or_else(|| {
            PublishError::Refused(Refusal::new(
                "tiktok.video.unuploadable_size",
                format!(
                    "A {file_size}-byte video cannot be expressed as a TikTok FILE_UPLOAD chunk \
                     plan (1–{} chunks of 5–64 MiB, final chunk ≤ 128 MiB).",
                    limits::MAX_CHUNKS
                ),
            ))
        })?;

        // Step 1: init.
        let init_body = json!({
            "post_info": {
                "title": limits::title_for(&request.caption),
                "privacy_level": privacy_level,
                "disable_duet": false,
                "disable_comment": false,
                "disable_stitch": false,
            },
            "source_info": {
                "source": "FILE_UPLOAD",
                "video_size": plan.video_size,
                "chunk_size": plan.chunk_size,
                "total_chunk_count": plan.total_chunk_count,
            },
        });
        let init_request = HttpRequest::post_json(
            self.endpoints.video_init(),
            Vec::new(),
            self.json_headers(),
            serde_json::to_vec(&init_body).unwrap_or_default(),
        );
        let init_value = self.send_json(Stage::Init, init_request).await?;
        let publish_id = required_string(&init_value, "publish_id", Stage::Init)?;
        let upload_url = required_string(&init_value, "upload_url", Stage::Init)?;

        // Step 2: upload the bytes.
        let path = match &request.source {
            MediaSource::LocalFile(path) => path.clone(),
            MediaSource::PublicUrl(_) => unreachable!("preflight refused a URL"),
        };
        self.upload_file(
            &upload_url,
            &plan,
            &publish_id,
            &path,
            Operation::PublishVideo,
        )
        .await?;

        // Step 3: poll the status.
        let status = self.poll_status(&publish_id).await?;
        let visibility = visibility::receipt_entry(
            request.visibility.as_deref(),
            Some(privacy_level.as_str()),
            Route::Api,
        );
        match status {
            PublishStatus::Published {
                status,
                post_id,
                post_url,
            } => {
                if post_id.is_none() && post_url.is_none() {
                    return Err(PublishError::PublishUnverified {
                        publish_id,
                        detail:
                            "SUCCESS response did not contain a published post ID or public URL"
                                .to_string(),
                    });
                }
                Ok(PublishReceipt {
                    publish_id,
                    post_id,
                    post_url,
                    privacy_level,
                    status,
                    visibility,
                })
            }
            PublishStatus::Failed { detail } => {
                Err(PublishError::PublishFailed { publish_id, detail })
            }
            PublishStatus::Processing { raw } => Err(self.unconfirmed(
                Operation::PublishVideo,
                &publish_id,
                format!(
                    "publish {publish_id} was still {raw} when the polling budget ran out; it \
                     may still complete."
                ),
            )),
        }
    }

    /// Upload a video as an inbox draft (`video.upload` scope).
    ///
    /// Nothing is published: the draft is delivered to the creator's TikTok
    /// inbox and finished by hand in the app. The result is honestly pending
    /// with the `publish_id` — never reported as posted. A requested visibility
    /// is refused, because a draft publishes nothing and cannot honour it.
    pub async fn upload_draft(
        &self,
        request: PublishRequest,
    ) -> Result<DraftReceipt, PublishError> {
        self.preflight_common(&request)?;
        if let Some(refusal) = visibility_refusal(request.visibility.as_deref(), Route::InboxDraft)
        {
            return Err(refusal.into());
        }

        let path = match &request.source {
            MediaSource::LocalFile(path) => path.clone(),
            MediaSource::PublicUrl(_) => {
                return Err(public_url_refusal(&request.source)
                    .map(PublishError::Refused)
                    .unwrap_or_else(|| {
                        PublishError::Refused(Refusal::new(
                            "tiktok.media.needs_local_file",
                            "TikTok FILE_UPLOAD needs a local file.",
                        ))
                    }))
            }
        };
        let file_size = std::fs::metadata(&path)
            .map_err(|error| PublishError::MediaIo {
                detail: format!("could not stat {}: {error}", path.display()),
            })?
            .len();
        let plan = limits::ChunkPlan::for_size(file_size).ok_or_else(|| {
            PublishError::Refused(Refusal::new(
                "tiktok.video.unuploadable_size",
                format!(
                    "A {file_size}-byte video cannot be expressed as a TikTok FILE_UPLOAD chunk \
                     plan (1–{} chunks of 5–64 MiB, final chunk ≤ 128 MiB).",
                    limits::MAX_CHUNKS
                ),
            ))
        })?;

        let body = json!({
            "source_info": {
                "source": "FILE_UPLOAD",
                "video_size": plan.video_size,
                "chunk_size": plan.chunk_size,
                "total_chunk_count": plan.total_chunk_count,
            },
        });
        let request = HttpRequest::post_json(
            self.endpoints.video_upload(),
            vec![
                ("draft".to_string(), "true".to_string()),
                ("upload_mode".to_string(), "FILE_UPLOAD".to_string()),
            ],
            self.json_headers(),
            serde_json::to_vec(&body).unwrap_or_default(),
        );
        let value = self.send_json(Stage::DraftInit, request).await?;
        let publish_id = required_string(&value, "publish_id", Stage::DraftInit)?;
        let upload_url = required_string(&value, "upload_url", Stage::DraftInit)?;

        self.upload_file(
            &upload_url,
            &plan,
            &publish_id,
            &path,
            Operation::UploadDraft,
        )
        .await?;
        Ok(DraftReceipt {
            publish_id,
            status: "DRAFT_UPLOADED",
            message: DRAFT_PENDING_MESSAGE,
        })
    }

    /// `GET /v2/user/info/?fields=open_id,display_name,follower_count` — the
    /// account identity, for health.
    pub async fn identity(&self) -> Result<Identity, PublishError> {
        if !self.credentials.is_complete() {
            return Err(Self::not_configured().into());
        }
        let request = HttpRequest::get(
            self.endpoints.user_info(),
            vec![("fields".to_string(), IDENTITY_FIELDS.to_string())],
        );
        let mut request = request;
        request.headers = self.auth_headers();
        let value = self.send_json(Stage::Identity, request).await?;
        let user = value
            .get("data")
            .and_then(|data| data.get("user"))
            .ok_or_else(|| PublishError::MissingField {
                stage: Stage::Identity,
                field: "data.user",
                body: head(&value.to_string()),
            })?;
        let open_id = user
            .get("open_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if open_id.is_empty() {
            return Err(PublishError::MissingField {
                stage: Stage::Identity,
                field: "open_id",
                body: head(&value.to_string()),
            });
        }
        Ok(Identity {
            open_id,
            display_name: user
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            follower_count: user
                .get("follower_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        })
    }

    /// `GET /v2/user/info/?fields=follower_count` — the follower count.
    pub async fn followers(&self) -> Result<u64, PublishError> {
        if !self.credentials.is_complete() {
            return Err(Self::not_configured().into());
        }
        let mut request = HttpRequest::get(
            self.endpoints.user_info(),
            vec![("fields".to_string(), FOLLOWER_FIELDS.to_string())],
        );
        request.headers = self.auth_headers();
        let value = self.send_json(Stage::Identity, request).await?;
        Ok(value
            .get("data")
            .and_then(|data| data.get("user"))
            .and_then(|user| user.get("follower_count"))
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }

    /// Delete a TikTok post — refused locally, because the Content Posting API
    /// has no delete endpoint.
    ///
    /// The Python uploader deletes through the `www.tiktok.com` web session (a
    /// cookie jar) or the browser publisher. This crate has neither, so the
    /// delete is `DeleteOutcome::Unsupported` with `TIKTOK_DELETE_UNSUPPORTED`
    /// and **no request is sent**. The post is still live; a human removes it
    /// in the TikTok app.
    pub async fn delete(&self, post_id: &str) -> DeleteReport {
        DeleteReport::unsupported(
            post_id,
            "TIKTOK_DELETE_UNSUPPORTED: the TikTok Content Posting API has no delete endpoint. \
             The post is still live — remove it in the TikTok app (the Python engine's web-session \
             and browser delete paths are not part of the Rust core).",
        )
    }

    /// Settle an [`PublishError::Unconfirmed`] by reading the publish status
    /// back.
    ///
    /// `status/fetch` is the only read-back the Content Posting API offers. A
    /// published status is [`ReconcileOutcome::Found`]; a terminal `FAIL` is
    /// [`ReconcileOutcome::Absent`] (the publish provably never produced a
    /// post, so a retry is safe); anything still processing, or an
    /// unrecognised status, is [`ReconcileOutcome::Unknown`] — never `Absent`,
    /// because claiming absence would invite a retry that duplicates the post.
    pub async fn reconcile(
        &self,
        unconfirmed: &Unconfirmed,
    ) -> Result<ReconcileOutcome, PublishError> {
        if unconfirmed.platform != Platform::TikTok {
            return Err(PublishError::CannotReconcile {
                detail: format!(
                    "the outcome belongs to {}, not TikTok",
                    unconfirmed.platform.label()
                ),
            });
        }
        if !self.credentials.is_complete() {
            return Err(Self::not_configured().into());
        }
        let publish_id = unconfirmed
            .candidates
            .iter()
            .find(|candidate| candidate.kind == CandidateKind::PublishId)
            .map(|candidate| candidate.id.clone())
            .or_else(|| match &unconfirmed.reconciliation {
                Reconciliation::ReadPublishStatus { publish_id, .. } => Some(publish_id.clone()),
                _ => None,
            });
        let Some(publish_id) = publish_id.filter(|id| !id.trim().is_empty()) else {
            return Err(PublishError::CannotReconcile {
                detail: "the unconfirmed outcome does not name a publish_id".to_string(),
            });
        };

        let status = self.fetch_status(&publish_id).await?;
        match status {
            PublishStatus::Published {
                post_id, post_url, ..
            } => match post_id {
                Some(post_id) => Ok(ReconcileOutcome::Found {
                    post_id,
                    url: post_url,
                }),
                None => Ok(ReconcileOutcome::unknown(format!(
                    "publish {publish_id} reports published but returned no post id; check the \
                     TikTok profile before retrying"
                ))),
            },
            PublishStatus::Failed { detail: _ } => Ok(ReconcileOutcome::Absent),
            PublishStatus::Processing { raw } => Ok(ReconcileOutcome::unknown(format!(
                "publish {publish_id} is still {raw}; it may still complete — check again before \
                 retrying"
            ))),
        }
    }

    /// Resolve the privacy level for a publish, or refuse.
    ///
    /// A requested level that the route cannot express, or that
    /// `creator_info/query` does not offer this client, is a refusal with zero
    /// publish attempts — never a silent downgrade.
    fn resolve_privacy_level(
        &self,
        requested: Option<&str>,
        offered: Option<&[String]>,
    ) -> Result<String, PublishError> {
        let Some(requested) = visibility::normalize(requested) else {
            return Ok(Self::default_privacy_level(offered));
        };
        let row = visibility::support(Route::Api);
        let Some(privacy_level) = row.level_for(Some(&requested)) else {
            let sentence = visibility::refusal(Some(&requested), Route::Api)
                .unwrap_or_else(|| format!("{requested} has no TikTok level."));
            return Err(Refusal::new(
                visibility::TIKTOK_VISIBILITY_REFUSED,
                format!("{}: {sentence}", visibility::TIKTOK_VISIBILITY_REFUSED),
            )
            .into());
        };
        if let Some(offered) = offered {
            if !offered.iter().any(|level| level == privacy_level) {
                let listed = if offered.is_empty() {
                    "none".to_string()
                } else {
                    offered.join(", ")
                };
                return Err(Refusal::new(
                    visibility::TIKTOK_VISIBILITY_REFUSED,
                    format!(
                        "{}: requested visibility {requested} needs privacy_level {privacy_level}, \
                         which creator_info/query does not offer this client (offered: {listed}). \
                         Nothing was uploaded — xPST refuses rather than publishing at a different \
                         level. Drop --visibility {requested} to let xPST pick a permitted level, \
                         or get the TikTok client audited for this level.",
                        visibility::TIKTOK_VISIBILITY_REFUSED
                    ),
                )
                .into());
            }
        }
        Ok(privacy_level.to_string())
    }

    /// Stream the local file to `upload_url` in `plan` chunks.
    ///
    /// The descriptor is held open for the whole upload and read one chunk at a
    /// time, so a 1 GiB video is a 64 MiB buffer rather than a 1 GiB
    /// allocation. A lost answer on a chunk is [`PublishError::Unconfirmed`]
    /// carrying the `publish_id` and the `operation` this upload belongs to —
    /// a Direct Post (`Operation::PublishVideo`, which may publish the video)
    /// or an inbox draft (`Operation::UploadDraft`, which publishes nothing
    /// and may leave a draft in the creator's inbox). The stage of a transport
    /// or upload failure follows the same route (`Stage::Upload` vs
    /// `Stage::DraftUpload`).
    async fn upload_file(
        &self,
        upload_url: &str,
        plan: &limits::ChunkPlan,
        publish_id: &str,
        path: &std::path::Path,
        operation: Operation,
    ) -> Result<(), PublishError> {
        let stage = upload_stage(operation);
        let mut file =
            tokio::fs::File::open(path)
                .await
                .map_err(|error| PublishError::MediaIo {
                    detail: format!("could not open {}: {error}", path.display()),
                })?;
        for index in 0..plan.total_chunk_count {
            let (first, last) = plan.range(index).ok_or_else(|| PublishError::MediaIo {
                detail: format!("chunk {index} is outside the plan"),
            })?;
            let length = last - first + 1;
            let bytes = read_exact_at(&mut file, first, length).await?;
            let headers = vec![
                (
                    "Content-Range".to_string(),
                    format!("bytes {first}-{last}/{}", plan.video_size),
                ),
                ("Content-Length".to_string(), length.to_string()),
            ];
            let request = HttpRequest::put_bytes(upload_url.to_string(), headers, bytes);
            let response = match self.transport.send(&request).await {
                Ok(response) => response,
                Err(error) if error.kind.is_pre_send() => {
                    return Err(PublishError::Transport {
                        stage,
                        detail: error.message,
                    })
                }
                Err(error) => {
                    return Err(self.unconfirmed(
                        operation,
                        publish_id,
                        format!(
                            "the upload of chunk {index} was written and no answer came back ({}: \
                             {}). {}",
                            error.kind.as_str(),
                            error.message,
                            lost_answer_consequence(operation)
                        ),
                    ))
                }
            };
            if response.is_success() {
                continue;
            }
            let outcome = classify::classify(&response);
            if !outcome.is_success() {
                if outcome.is_transient() {
                    return Err(PublishError::UploadRejected {
                        stage,
                        detail: format!("{}: {}", outcome.label(), outcome.user_message()),
                        retriable: true,
                    });
                }
                if matches!(
                    outcome,
                    ResponseOutcome::AuthExpired { .. }
                        | ResponseOutcome::RateLimited { .. }
                        | ResponseOutcome::PermissionDenied { .. }
                ) {
                    return Err(PublishError::Response {
                        stage: Stage::Upload,
                        outcome,
                    });
                }
                return Err(PublishError::UploadRejected {
                    stage,
                    detail: format!("HTTP {}: {}", response.status, head(&response.body)),
                    retriable: false,
                });
            }
        }
        Ok(())
    }

    /// Poll `status/fetch` until the publish is terminal or the budget runs out.
    async fn poll_status(&self, publish_id: &str) -> Result<PublishStatus, PublishError> {
        let started = self.clock.now_ms();
        let mut delay = self.policy.poll.first_delay_ms;
        let mut last_error = String::new();
        loop {
            match self.fetch_status(publish_id).await {
                Ok(status) => match status {
                    PublishStatus::Published { .. } | PublishStatus::Failed { .. } => {
                        return Ok(status)
                    }
                    PublishStatus::Processing { .. } => last_error.clear(),
                },
                Err(PublishError::Transport { detail, .. }) => last_error = detail,
                Err(PublishError::Response { outcome, .. }) if outcome.is_transient() => {
                    last_error = format!("{}: {}", outcome.label(), outcome.user_message());
                }
                Err(error) => return Err(error),
            }
            let elapsed = self.clock.now_ms().saturating_sub(started);
            if elapsed.saturating_add(delay) > self.policy.poll.max_total_ms {
                let detail = if last_error.is_empty() {
                    format!(
                        "publish {publish_id} did not reach a terminal status within {} seconds; \
                         it may still complete.",
                        self.policy.poll.max_total_ms / 1000
                    )
                } else {
                    format!(
                        "publish {publish_id} did not reach a terminal status within {} seconds. \
                         Last status query failed: {last_error}. It may still complete.",
                        self.policy.poll.max_total_ms / 1000
                    )
                };
                return Err(self.unconfirmed(Operation::PublishVideo, publish_id, detail));
            }
            self.clock.sleep_ms(delay).await;
            delay = self.policy.poll.next_delay(delay);
        }
    }

    /// One `POST /v2/post/publish/status/fetch/` call.
    async fn fetch_status(&self, publish_id: &str) -> Result<PublishStatus, PublishError> {
        let body = json!({ "publish_id": publish_id });
        let request = HttpRequest::post_json(
            self.endpoints.status_fetch(),
            Vec::new(),
            self.json_headers(),
            serde_json::to_vec(&body).unwrap_or_default(),
        );
        let value = self.send_json(Stage::PollStatus, request).await?;
        Ok(read_publish_status(&value))
    }

    /// The `Unconfirmed` outcome for a request that may have landed.
    ///
    /// `operation` is the call whose answer was lost: `Operation::PublishVideo`
    /// for a Direct Post (`video/init/`), `Operation::UploadDraft` for an inbox
    /// draft (`video/upload/`). The reconciliation is the same `status/fetch`
    /// read-back for both — it is the only read-back the API offers — but the
    /// operation names the endpoint that was actually called, so the message
    /// never tells a draft operator that a video may have been published.
    fn unconfirmed(&self, operation: Operation, publish_id: &str, detail: String) -> PublishError {
        PublishError::Unconfirmed(Unconfirmed::new(
            Platform::TikTok,
            operation,
            vec![Candidate::publish_id(publish_id)],
            Reconciliation::ReadPublishStatus {
                publish_id: publish_id.to_string(),
                url: self.endpoints.status_fetch(),
            },
            detail,
        ))
    }

    fn auth_headers(&self) -> Vec<(String, String)> {
        vec![(
            "Authorization".to_string(),
            format!("Bearer {}", self.credentials.access_token),
        )]
    }

    fn json_headers(&self) -> Vec<(String, String)> {
        let mut headers = self.auth_headers();
        headers.push(("Content-Type".to_string(), JSON_CONTENT_TYPE.to_string()));
        headers
    }

    async fn send_json(&self, stage: Stage, request: HttpRequest) -> Result<Value, PublishError> {
        let response =
            self.transport
                .send(&request)
                .await
                .map_err(|error| PublishError::Transport {
                    stage,
                    detail: error.message,
                })?;
        let outcome = classify::classify(&response);
        if !outcome.is_success() {
            return Err(PublishError::Response { stage, outcome });
        }
        let value: Value =
            serde_json::from_str(&response.body).map_err(|_| PublishError::MalformedBody {
                stage,
                detail: head(&response.body),
            })?;
        if !value.is_object() {
            return Err(PublishError::MalformedBody {
                stage,
                detail: head(&response.body),
            });
        }
        Ok(value)
    }
}

/// The stage an upload failure belongs to, for the operation that owns it.
fn upload_stage(operation: Operation) -> Stage {
    match operation {
        Operation::UploadDraft => Stage::DraftUpload,
        _ => Stage::Upload,
    }
}

/// What a lost upload answer means for the operation that was in flight.
///
/// A Direct Post's bytes may become a published video; a draft's bytes may
/// become a draft in the creator's inbox and publish nothing.
fn lost_answer_consequence(operation: Operation) -> &'static str {
    match operation {
        Operation::UploadDraft => {
            "TikTok may have received the draft bytes; the draft may be waiting in the creator's \
             TikTok inbox (nothing is published until the creator finishes it in the app)."
        }
        _ => "TikTok may have received the bytes and may publish the video.",
    }
}

/// The refusal for a public URL on a `FILE_UPLOAD`-only destination.
#[must_use]
pub fn public_url_refusal(source: &MediaSource) -> Option<Refusal> {
    let MediaSource::PublicUrl(url) = source else {
        return None;
    };
    Some(Refusal::new(
        "tiktok.media.needs_local_file",
        format!(
            "TikTok FILE_UPLOAD needs a local video file; {url} is a URL. TikTok's PULL_FROM_URL \
             transport requires a domain verified in the TikTok developer portal, which this \
             crate does not implement — download the video and publish the local file."
        ),
    ))
}

/// The refusal for a requested visibility this route cannot honour.
fn visibility_refusal(requested: Option<&str>, route: Route) -> Option<Refusal> {
    let sentence = visibility::refusal(requested, route)?;
    Some(Refusal::new(
        visibility::TIKTOK_VISIBILITY_REFUSED,
        format!("{}: {sentence}", visibility::TIKTOK_VISIBILITY_REFUSED),
    ))
}

/// A required string field of a TikTok payload.
fn required_string(
    value: &Value,
    field: &'static str,
    stage: Stage,
) -> Result<String, PublishError> {
    value
        .get("data")
        .and_then(|data| data.get(field))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| PublishError::MissingField {
            stage,
            field,
            body: head(&value.to_string()),
        })
}

/// The publish status, from whatever shape the payload used.
#[must_use]
pub fn read_publish_status(value: &Value) -> PublishStatus {
    let data = value.get("data").cloned().unwrap_or(Value::Null);
    let raw = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase();
    if FAILED_STATUSES.contains(&raw.as_str()) {
        let detail = data
            .get("fail_reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
            .unwrap_or("unknown")
            .to_string();
        return PublishStatus::Failed { detail };
    }
    if PUBLISHED_STATUSES.contains(&raw.as_str()) {
        let post_id = first_string(
            &data,
            &[
                "publicaly_available_post_id",
                "publicly_available_post_id",
                "share_id",
                "post_id",
            ],
        );
        let post_url = first_string(
            &data,
            &[
                "publicaly_available_post_url",
                "publicly_available_post_url",
                "share_url",
                "post_url",
            ],
        );
        return PublishStatus::Published {
            status: raw,
            post_id,
            post_url,
        };
    }
    PublishStatus::Processing { raw }
}

/// The first non-empty string (or first element of a string array) among
/// `fields`.
///
/// TikTok's own field names carry the typo `publicaly_available_post_id`; the
/// Python reference reads that spelling first and the corrected one second, so
/// this crate does too.
fn first_string(data: &Value, fields: &[&str]) -> Option<String> {
    for field in fields {
        match data.get(*field) {
            Some(Value::String(text)) if !text.is_empty() => return Some(text.clone()),
            Some(Value::Array(items)) => {
                if let Some(first) = items.first().and_then(Value::as_str) {
                    if !first.is_empty() {
                        return Some(first.to_string());
                    }
                }
            }
            Some(Value::Number(number)) => return Some(number.to_string()),
            _ => {}
        }
    }
    None
}

/// Read exactly `length` bytes at `offset` from a held descriptor.
///
/// A short read is a failure, never a smaller chunk: a truncated file must not
/// be uploaded as if it were complete.
async fn read_exact_at(
    file: &mut tokio::fs::File,
    offset: u64,
    length: u64,
) -> Result<Vec<u8>, PublishError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
    file.seek(SeekFrom::Start(offset))
        .await
        .map_err(|error| PublishError::MediaIo {
            detail: format!("could not seek to {offset}: {error}"),
        })?;
    let capacity = usize::try_from(length).unwrap_or(usize::MAX);
    let mut buffer = vec![0u8; capacity];
    let mut filled = 0usize;
    while filled < capacity {
        let read =
            file.read(&mut buffer[filled..])
                .await
                .map_err(|error| PublishError::MediaIo {
                    detail: format!("could not read at {offset}: {error}"),
                })?;
        if read == 0 {
            return Err(PublishError::MediaIo {
                detail: format!(
                    "the file ended after {} of {length} bytes at offset {offset}; it was \
                     truncated during the upload",
                    filled
                ),
            });
        }
        filled += read;
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_never_render_their_token() {
        let credentials = Credentials::new("SECRET-TOKEN");
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
    }

    #[test]
    fn the_endpoints_default_to_the_pinned_base() {
        let endpoints = Endpoints::default();
        assert_eq!(endpoints.api, "https://open.tiktokapis.com");
        assert_eq!(
            endpoints.creator_info(),
            "https://open.tiktokapis.com/v2/post/publish/creator_info/query/"
        );
        assert_eq!(
            endpoints.video_init(),
            "https://open.tiktokapis.com/v2/post/publish/video/init/"
        );
        assert_eq!(
            endpoints.video_upload(),
            "https://open.tiktokapis.com/v2/post/publish/video/upload/"
        );
        assert_eq!(
            endpoints.status_fetch(),
            "https://open.tiktokapis.com/v2/post/publish/status/fetch/"
        );
        assert_eq!(
            endpoints.user_info(),
            "https://open.tiktokapis.com/v2/user/info/"
        );
    }

    #[test]
    fn the_default_privacy_level_prefers_public_then_self_only_then_sorted_first() {
        assert_eq!(
            Publisher::<DummyTransport, SystemClock>::default_privacy_level(None),
            "PUBLIC_TO_EVERYONE"
        );
        assert_eq!(
            Publisher::<DummyTransport, SystemClock>::default_privacy_level(Some(&[
                "PUBLIC_TO_EVERYONE".to_string(),
                "SELF_ONLY".to_string()
            ])),
            "PUBLIC_TO_EVERYONE"
        );
        assert_eq!(
            Publisher::<DummyTransport, SystemClock>::default_privacy_level(Some(&[
                "SELF_ONLY".to_string(),
                "MUTUAL_FOLLOW_FRIENDS".to_string()
            ])),
            "SELF_ONLY"
        );
        assert_eq!(
            Publisher::<DummyTransport, SystemClock>::default_privacy_level(Some(&[
                "MUTUAL_FOLLOW_FRIENDS".to_string(),
                "FOLLOWER_OF_CREATOR".to_string()
            ])),
            "FOLLOWER_OF_CREATOR"
        );
    }

    struct DummyTransport;

    impl Transport for DummyTransport {
        async fn send(
            &self,
            _request: &HttpRequest,
        ) -> Result<crate::transport::HttpResponse, crate::transport::TransportError> {
            Err(crate::transport::TransportError::post_send("dummy"))
        }
    }
}
