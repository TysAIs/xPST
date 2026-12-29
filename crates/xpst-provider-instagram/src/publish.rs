//! The publish sequence: container → (upload) → status → publish.
//!
//! Meta's contract is the same for every content type: create a media container,
//! wait until the container is ready, then publish it. What differs is how the
//! bytes get there:
//!
//! * video from a local file — a resumable upload session
//!   (`upload_type=resumable`, bytes to `rupload.facebook.com`);
//! * video from a public URL — the platform fetches it (`video_url`);
//! * a feed image — always a public URL (`image_url`), never an upload;
//! * a carousel — one child container per item, then a `CAROUSEL` container that
//!   lists them.
//!
//! Every wait in this file is bounded. Instagram's guide recommends checking a
//! container's status "once per minute, for no more than 5 minutes", so the
//! default policy is five checks across a five-minute wall-clock cap; the loop
//! stops on whichever bound is hit first and reports the timeout as its own
//! outcome rather than spinning.
//!
//! # Async, and why it matters
//!
//! The wait is a `tokio::time::sleep`, so it is cancellable: `SIGINT`, a
//! graceful `xpst serve` shutdown and a `tokio::time::timeout` all interrupt it
//! immediately. The previous version slept on a `std::thread` inside
//! `spawn_blocking`, which pinned a blocking-pool thread for five minutes and
//! could not be interrupted at all.
//!
//! # Streaming, not buffering
//!
//! A local video is opened **once**, before the container is created, and read
//! one chunk at a time from that held descriptor. The previous version called
//! `std::fs::read` and held the whole file in RAM — a 1 GB Reel was a 1 GB
//! allocation, and a file replaced mid-upload was silently read from two
//! different versions.
//!
//! # The upload endpoint lies with a 2xx
//!
//! `rupload.facebook.com` answers **2xx** for a rejected chunk, with the reason
//! in `debug_info` and `success` absent or `false`. Treating a 2xx as success
//! there is how a broken upload becomes a five-minute processing timeout. Every
//! 2xx is parsed and checked, and a retriable rejection is recovered by asking
//! the endpoint for its own offset (`GET <rupload_uri>`) rather than resending
//! from a guess.
//!
//! # `media_publish` has no idempotency key
//!
//! It is the call that creates the post. A lost answer therefore cannot be
//! reported as a failure — that invites the retry that duplicates the post — and
//! it cannot be reported as published, because nobody saw a media id. That is
//! [`PublishError::Unconfirmed`], carrying the container id, and
//! [`Publisher::resume_publish`] finishes the job by reading the container back
//! *before* publishing again.

use std::fmt;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use xpst_provider::http::redact_url;
use xpst_provider::{Candidate, Operation, Platform, Reconciliation, Unconfirmed};

use crate::capability;
use crate::classify::{self, head};
use crate::error::{PublishError, Refusal, Stage};
use crate::limits::{self, VideoKind};
use crate::media::{MediaMeasurements, MediaSource};
use crate::transport::{HttpRequest, Transport};

/// The Graph API version every URL in this crate is built from.
///
/// Mirrors `src/xpst/utils/graph_api.py::GRAPH_API_VERSION` so the two engines
/// cannot disagree about which version they call. Meta removes a version about
/// two years after release, so this is one line and one test to bump, never a
/// literal scattered through the code.
pub const GRAPH_API_VERSION: &str = "v26.0";

/// How many times one chunk may fail before the upload is abandoned.
pub const MAX_CHUNK_RETRIES: u32 = 5;

/// How many times the server may report an offset *behind* ours before the
/// upload is abandoned.
///
/// A rewind is legitimate once (a chunk was accepted partially), but a server
/// that keeps rewinding is either broken or being fed a file that is changing
/// underneath us. Bounding it turns an infinite loop into a reported failure.
pub const MAX_RUPLOAD_REWINDS: u32 = 5;

/// Where the two hosts live. Injectable so a test — or a later redirect through
/// a proxy — never has to rewrite URLs by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// `graph.facebook.com/<version>`.
    pub graph: String,
    /// `rupload.facebook.com/ig-api-upload/<version>`.
    pub rupload: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            graph: format!("https://graph.facebook.com/{GRAPH_API_VERSION}"),
            rupload: format!("https://rupload.facebook.com/ig-api-upload/{GRAPH_API_VERSION}"),
        }
    }
}

/// What the caller must already have: a token with `instagram_content_publish`
/// and the Instagram professional account's id.
///
/// `Debug` is hand-written (`H-07`): the token is a bearer credential, and a
/// derived `Debug` prints it into every log line, panic message and test failure
/// that formats a `Credentials`.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_token: String,
    pub user_id: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field("user_id", &self.user_id)
            .finish()
    }
}

impl Credentials {
    pub fn new(access_token: impl Into<String>, user_id: impl Into<String>) -> Self {
        Self {
            access_token: access_token.into(),
            user_id: user_id.into(),
        }
    }

    /// Whether both halves are present, so a caller can refuse before dialling.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.access_token.trim().is_empty() && !self.user_id.trim().is_empty()
    }
}

/// The clock the sequence reads and sleeps on.
///
/// A seam, not a convenience: it is what lets the status-timeout test prove the
/// bound in milliseconds instead of five real minutes, and it keeps the poll
/// policy honest about *elapsed* time rather than about how many times a loop
/// happened to run.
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

/// How long to wait for processing, and how many times to ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollPolicy {
    /// Delay between status checks.
    pub interval_ms: u64,
    /// Hard ceiling on status requests.
    pub max_attempts: u32,
    /// Hard ceiling on elapsed time, sleeps included.
    pub max_total_ms: u64,
}

impl Default for PollPolicy {
    fn default() -> Self {
        // Meta's own recommendation: "query a container's status once per
        // minute, for no more than 5 minutes". Five checks at 60s is inside
        // that, and it is also inside the 200-calls-per-hour budget that makes
        // the Python engine's 5s × 60 inline loop look expensive.
        Self {
            interval_ms: 60_000,
            max_attempts: 5,
            max_total_ms: 300_000,
        }
    }
}

/// Behaviour knobs that are not provider limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub poll: PollPolicy,
    /// Bytes per resumable-upload request. 8 MiB is Meta's own example size and
    /// keeps a retryable chunk small enough to resend.
    pub chunk_bytes: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            poll: PollPolicy::default(),
            chunk_bytes: 8 * 1024 * 1024,
        }
    }
}

/// One item of a carousel.
#[derive(Debug, Clone, PartialEq)]
pub struct CarouselItem {
    pub source: MediaSource,
    pub measurements: MediaMeasurements,
}

impl CarouselItem {
    #[must_use]
    pub fn new(source: MediaSource, measurements: MediaMeasurements) -> Self {
        Self {
            source,
            measurements,
        }
    }
}

/// What the caller wants published.
#[derive(Debug, Clone, PartialEq)]
pub enum InstagramPost {
    /// A Reel: local file (resumable upload) or public video URL.
    Reel {
        source: MediaSource,
        measurements: MediaMeasurements,
    },
    /// A feed image. Always a public URL.
    Image {
        source: MediaSource,
        measurements: MediaMeasurements,
    },
    /// A carousel of 2–10 items, each by its own kind's rule.
    Carousel { items: Vec<CarouselItem> },
}

/// One publish request.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishRequest {
    pub caption: String,
    pub post: InstagramPost,
    /// Posts this account published in the last 24 hours, as far as the caller
    /// knows. `Publisher::publishing_usage` reads Meta's own counter when the
    /// caller would rather ask than remember.
    pub posts_in_last_24h: u32,
}

/// What a successful publish produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReceipt {
    /// The Instagram media id returned by `media_publish`.
    ///
    /// `None` means the publication was proven another way — the container's own
    /// `PUBLISHED` status, seen by [`Publisher::resume_publish`] — and the media
    /// id has to be looked up. It is never `None` for a publish that received
    /// Meta's answer, and [`Self::container_id`] identifies the post either way.
    pub media_id: Option<String>,
    /// The container that was published.
    pub container_id: String,
    /// How many status checks this call spent waiting for processing.
    pub status_polls: u32,
}

/// Meta's own view of the 24-hour publishing allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishingUsage {
    pub quota_usage: u32,
    pub quota_total: u32,
    pub quota_duration_seconds: u64,
}

/// A container that was created but not yet published.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Container {
    id: String,
    /// The upload URL when Meta returned one. The reference documents the
    /// resumable response as `{"id": …, "uri": …}`; when a server omits `uri`
    /// the documented path is reconstructed from the id.
    uri: Option<String>,
}

/// The state a container reported.
///
/// Every documented value has its own variant (`C-12`). The previous version
/// knew only `FINISHED` and `PUBLISHED`, so `ERROR` and `EXPIRED` fell through
/// to "keep polling" and burned the whole five-minute budget on a container that
/// could never finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerState {
    /// `FINISHED`: processed and ready to publish.
    Finished,
    /// `IN_PROGRESS` (or any state that is neither terminal nor published).
    InProgress { raw: String },
    /// `PUBLISHED`: the container already became a post.
    Published,
    /// `ERROR`: Meta failed to process it.
    Error { detail: String },
    /// `EXPIRED`: Meta dropped it (containers live 24 hours).
    Expired { detail: String },
    /// A state this crate does not know. Treated as "not ready yet" so a new
    /// Meta state cannot be mistaken for success.
    Unknown { raw: String },
}

impl ContainerState {
    /// Whether this state is terminal (no further polling can help).
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Finished | Self::Published | Self::Error { .. } | Self::Expired { .. }
        )
    }
}

/// The sequence itself.
///
/// Holds shared references, so one publisher can be used from several tasks and
/// every method takes `&self`. The transport and clock are `&'a` rather than
/// owned because the caller (an adapter) owns them and may reuse them.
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
        if let Some(refusal) = limits::daily_cap_violation(request.posts_in_last_24h) {
            return Err(refusal);
        }
        if let Some(refusal) = limits::caption_check(&request.caption) {
            return Err(refusal);
        }

        match &request.post {
            InstagramPost::Reel {
                source,
                measurements,
            } => {
                if let Some(refusal) = limits::public_url_violation(source) {
                    return Err(refusal);
                }
                if let Some(refusal) =
                    limits::media_check_for(source, measurements, VideoKind::Reel)
                {
                    return Err(refusal);
                }
                Ok(())
            }
            InstagramPost::Image {
                source,
                measurements,
            } => {
                // The declaration answers before any upload: a local image is
                // not a request Meta would reject, it is a request that cannot
                // be expressed.
                if let Some(refusal) = capability::local_image_refusal(source) {
                    return Err(refusal);
                }
                if let Some(refusal) = limits::public_url_violation(source) {
                    return Err(refusal);
                }
                if let Some(refusal) = limits::image_violation(source.local_path(), measurements) {
                    return Err(refusal);
                }
                Ok(())
            }
            InstagramPost::Carousel { items } => {
                if let Some(refusal) = limits::carousel_violation(items.len()) {
                    return Err(refusal);
                }
                // Every local file is checked BEFORE the first child container is
                // created: a missing third item would otherwise leave two
                // orphaned children and a parent that can never be assembled.
                for item in items {
                    // The capability question comes first: a local image child
                    // cannot be published at all, so "host it at a URL" is the
                    // actionable answer even when the file is also missing.
                    if is_local_image(&item.source) {
                        if let Some(refusal) = capability::local_image_refusal(&item.source) {
                            return Err(refusal);
                        }
                    }
                    if let Some(path) = item.source.local_path() {
                        if let Some(refusal) = limits::local_file_violation(path) {
                            return Err(refusal);
                        }
                    }
                    if let Some(refusal) = limits::public_url_violation(&item.source) {
                        return Err(refusal);
                    }
                    let kind = if is_local_image(&item.source) {
                        VideoKind::Reel
                    } else {
                        VideoKind::CarouselChild
                    };
                    if let Some(refusal) =
                        limits::media_check_for(&item.source, &item.measurements, kind)
                    {
                        return Err(refusal);
                    }
                }
                Ok(())
            }
        }
    }

    /// Publish, refusing locally when the request cannot succeed.
    pub async fn publish(&self, request: PublishRequest) -> Result<PublishReceipt, PublishError> {
        self.preflight(&request)?;

        match request.post {
            InstagramPost::Reel {
                source,
                measurements,
            } => {
                self.publish_video(&request.caption, &source, &measurements)
                    .await
            }
            InstagramPost::Image { source, .. } => {
                self.publish_image(&request.caption, &source).await
            }
            InstagramPost::Carousel { items } => {
                self.publish_carousel(&request.caption, &items).await
            }
        }
    }

    /// Read Meta's own count of posts published in the last 24 hours.
    pub async fn publishing_usage(&self) -> Result<PublishingUsage, PublishError> {
        let url = format!(
            "{}/{}/content_publishing_limit",
            self.endpoints.graph, self.credentials.user_id
        );
        let token = self.credentials.access_token.clone();
        let request = HttpRequest::get(
            url,
            vec![
                ("fields".to_string(), "quota_usage,config".to_string()),
                ("access_token".to_string(), token),
            ],
        );
        let value = self.send_json(Stage::ReadQuota, request).await?;

        let entry = value
            .get("data")
            .and_then(Value::as_array)
            .and_then(|entries| entries.first())
            .ok_or_else(|| PublishError::MissingField {
                stage: Stage::ReadQuota,
                field: "data",
                body: head(&value.to_string()),
            })?;

        // Required, not defaulted: treating a missing counter as "no posts
        // today" would let the daily cap be bypassed by a response shape
        // change, which is the one direction this check must never fail in.
        let quota_usage = entry
            .get("quota_usage")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| PublishError::MissingField {
                stage: Stage::ReadQuota,
                field: "quota_usage",
                body: head(&entry.to_string()),
            })?;
        let config = entry.get("config");
        let quota_total = config
            .and_then(|config| config.get("quota_total"))
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(limits::MAX_POSTS_PER_DAY);
        let quota_duration_seconds = config
            .and_then(|config| config.get("quota_duration"))
            .and_then(Value::as_u64)
            .unwrap_or(86_400);

        Ok(PublishingUsage {
            quota_usage,
            quota_total,
            quota_duration_seconds,
        })
    }

    /// Known-id readback (M1.3 chunk C6): async
    /// `GET /{media_id}?fields=id,permalink`. 200 with a matching `id`
    /// -> `Found { post_id, url: permalink }`; Graph code `100` with
    /// subcode `33` -> `Absent`; everything else (401/403/429/5xx,
    /// transport failure, malformed body, mismatched id, invalid id,
    /// incomplete credentials) -> `Unknown`, never `Absent`.
    pub async fn readback_media(&self, media_id: &str) -> crate::readback::Readback {
        use crate::readback::Readback;
        if !crate::readback::is_valid_media_id(media_id) {
            return Readback::Unknown {
                detail: format!("invalid media id: {media_id:?}"),
            };
        }
        if !self.credentials.is_complete() {
            return Readback::Unknown {
                detail: "instagram credentials are incomplete, so no readback was attempted"
                    .to_owned(),
            };
        }
        let request = HttpRequest::get(
            format!("{}/{media_id}", self.endpoints.graph),
            vec![
                ("fields".to_string(), "id,permalink".to_string()),
                (
                    "access_token".to_string(),
                    self.credentials.access_token.clone(),
                ),
            ],
        );
        match self.transport.send(&request).await {
            Ok(response) => {
                crate::readback::classify_readback(response.status, &response.body, media_id)
            }
            Err(error) => Readback::Unknown {
                detail: format!("transport failed: {error}"),
            },
        }
    }

    /// Delete published media (M1.3 chunk C6, `H-15`): the Graph API
    /// does not support it, so this sends **zero** HTTP requests and
    /// returns the honest `Unsupported` outcome. The local tombstone
    /// is written separately by the delete orchestration (chunk C10).
    pub fn delete_media(&self, media_id: &str) -> crate::readback::DeleteOutcome {
        let _ = media_id;
        crate::readback::unsupported_delete()
    }

    async fn publish_video(
        &self,
        caption: &str,
        source: &MediaSource,
        _measurements: &MediaMeasurements,
    ) -> Result<PublishReceipt, PublishError> {
        let (container_id, status_polls) = match source.public_url() {
            Some(url) => {
                let container = self
                    .create_container(vec![
                        ("media_type".to_string(), "REELS".to_string()),
                        ("video_url".to_string(), url.to_string()),
                        ("caption".to_string(), caption.to_string()),
                    ])
                    .await?;
                let polls = self.poll_container(&container.id).await?;
                (container.id, polls)
            }
            None => {
                // Open the file BEFORE the container exists (`H-11`): a missing
                // or unreadable file must not leave an orphaned container, and
                // the size comes from the open descriptor so a file replaced
                // mid-upload cannot make the two disagree.
                let path = source.local_path().ok_or_else(|| {
                    PublishError::Refused(Refusal::new(
                        "instagram.media.not_local",
                        "The video source is neither a local file nor a public URL.",
                    ))
                })?;
                let mut file = tokio::fs::File::open(path).await.map_err(|error| {
                    PublishError::Refused(Refusal::new(
                        "instagram.media.unreadable",
                        format!("Could not read {}: {error}", path.display()),
                    ))
                })?;
                let total_bytes = file
                    .metadata()
                    .await
                    .map(|metadata| metadata.len())
                    .map_err(|error| {
                        PublishError::Refused(Refusal::new(
                            "instagram.media.unreadable",
                            format!("Could not size {}: {error}", path.display()),
                        ))
                    })?;
                if total_bytes == 0 {
                    return Err(limits::empty_media_refusal().into());
                }
                let container = self
                    .create_container(vec![
                        ("media_type".to_string(), "REELS".to_string()),
                        ("upload_type".to_string(), "resumable".to_string()),
                        ("caption".to_string(), caption.to_string()),
                    ])
                    .await?;
                self.upload_file(&container, &mut file, total_bytes).await?;
                let polls = self.poll_container(&container.id).await?;
                (container.id, polls)
            }
        };

        let media_id = self.publish_container(&container_id).await?;
        Ok(PublishReceipt {
            media_id: Some(media_id),
            container_id,
            status_polls,
        })
    }

    async fn publish_image(
        &self,
        caption: &str,
        source: &MediaSource,
    ) -> Result<PublishReceipt, PublishError> {
        // `preflight` refused this already; the unwrap-shaped branch keeps the
        // type system honest about it without inventing a URL.
        let Some(url) = source.public_url() else {
            return Err(capability::local_image_refusal(source)
                .unwrap_or_else(|| {
                    Refusal::new(
                        "instagram.image.needs_public_url",
                        "Instagram feed images need a public URL.",
                    )
                })
                .into());
        };

        let container = self
            .create_container(vec![
                ("image_url".to_string(), url.to_string()),
                ("caption".to_string(), caption.to_string()),
            ])
            .await?;
        let status_polls = self.poll_container(&container.id).await?;
        let media_id = self.publish_container(&container.id).await?;
        Ok(PublishReceipt {
            media_id: Some(media_id),
            container_id: container.id,
            status_polls,
        })
    }

    async fn publish_carousel(
        &self,
        caption: &str,
        items: &[CarouselItem],
    ) -> Result<PublishReceipt, PublishError> {
        let mut children: Vec<String> = Vec::with_capacity(items.len());
        let mut status_polls = 0;

        for item in items {
            let (child_id, polls) = self.create_carousel_child(item).await?;
            status_polls += polls;
            children.push(child_id);
        }

        let container = self
            .create_container(vec![
                ("media_type".to_string(), "CAROUSEL".to_string()),
                ("children".to_string(), children.join(",")),
                ("caption".to_string(), caption.to_string()),
            ])
            .await?;
        status_polls += self.poll_container(&container.id).await?;
        let media_id = self.publish_container(&container.id).await?;

        Ok(PublishReceipt {
            media_id: Some(media_id),
            container_id: container.id,
            status_polls,
        })
    }

    async fn create_carousel_child(
        &self,
        item: &CarouselItem,
    ) -> Result<(String, u32), PublishError> {
        match &item.source {
            MediaSource::PublicUrl(url) => {
                let mut form = vec![("is_carousel_item".to_string(), "true".to_string())];
                if is_video_url(url) {
                    form.push(("media_type".to_string(), "VIDEO".to_string()));
                    form.push(("video_url".to_string(), url.clone()));
                } else {
                    // Feed images need no `media_type`; the container is an image
                    // container by virtue of carrying `image_url`.
                    form.push(("image_url".to_string(), url.clone()));
                }
                let container = self.create_container(form).await?;
                // Both kinds are polled (`M-03`): Meta fetches an `image_url`
                // asynchronously too, and creating the parent `CAROUSEL` while a
                // child is still being fetched fails with `2207032`. An image
                // child that is already ready completes in one fast check.
                let polls = self.poll_container(&container.id).await?;
                Ok((container.id, polls))
            }
            MediaSource::LocalFile(path) => {
                let mut file = tokio::fs::File::open(path).await.map_err(|error| {
                    PublishError::Refused(Refusal::new(
                        "instagram.media.unreadable",
                        format!("Could not read {}: {error}", path.display()),
                    ))
                })?;
                let total_bytes = file
                    .metadata()
                    .await
                    .map(|metadata| metadata.len())
                    .map_err(|error| {
                        PublishError::Refused(Refusal::new(
                            "instagram.media.unreadable",
                            format!("Could not size {}: {error}", path.display()),
                        ))
                    })?;
                if total_bytes == 0 {
                    return Err(limits::empty_media_refusal().into());
                }
                let container = self
                    .create_container(vec![
                        ("media_type".to_string(), "VIDEO".to_string()),
                        ("is_carousel_item".to_string(), "true".to_string()),
                        ("upload_type".to_string(), "resumable".to_string()),
                    ])
                    .await?;
                self.upload_file(&container, &mut file, total_bytes).await?;
                let polls = self.poll_container(&container.id).await?;
                Ok((container.id, polls))
            }
        }
    }

    async fn create_container(
        &self,
        params: Vec<(String, String)>,
    ) -> Result<Container, PublishError> {
        let url = format!(
            "{}/{}/media",
            self.endpoints.graph, self.credentials.user_id
        );
        let request = HttpRequest::post_form(url, self.with_token(params));
        let value = self.send_json(Stage::CreateContainer, request).await?;

        let id = self.required_string(&value, "id", Stage::CreateContainer)?;
        let uri = value
            .get("uri")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        Ok(Container { id, uri })
    }

    /// `POST /<ig-id>/media_publish` — the call that creates the post.
    ///
    /// Every ambiguity here is [`PublishError::Unconfirmed`] carrying the
    /// container id (`H-03`), because Meta has no idempotency key: a 5xx, a
    /// timeout, a truncated 2xx or a 2xx without an `id` may all have committed.
    /// Only a failure that provably never left the process is a plain
    /// [`PublishError::Transport`].
    async fn publish_container(&self, container_id: &str) -> Result<String, PublishError> {
        let url = format!(
            "{}/{}/media_publish",
            self.endpoints.graph, self.credentials.user_id
        );
        let request = HttpRequest::post_form(
            url,
            self.with_token(vec![("creation_id".to_string(), container_id.to_string())]),
        );
        let response = match self.transport.send(&request).await {
            Ok(response) => response,
            Err(error) if error.kind.is_pre_send() => {
                return Err(PublishError::Transport {
                    stage: Stage::Publish,
                    detail: error.message,
                })
            }
            Err(error) => {
                return Err(self.unconfirmed_publish(
                    container_id,
                    format!(
                        "media_publish for container {container_id} was written and no answer \
                         came back ({}: {}). Meta may have published it.",
                        error.kind.as_str(),
                        error.message
                    ),
                ))
            }
        };

        let outcome = classify::classify(&response);
        if !outcome.is_success() {
            // A 5xx is the shape Meta answers *after* committing, so it is
            // unconfirmed rather than a clean failure. The status is the test,
            // not the classification: a 5xx carrying a JSON error envelope
            // classifies as `ApiError`, and one without classifies as
            // `UnexpectedStatus`, but both may have committed.
            if (500..600).contains(&response.status) {
                return Err(self.unconfirmed_publish(
                    container_id,
                    format!(
                        "media_publish for container {container_id} answered HTTP {} ({}); Meta \
                         may have published it before failing.",
                        response.status,
                        outcome.label()
                    ),
                ));
            }
            return Err(PublishError::Response {
                stage: Stage::Publish,
                outcome,
            });
        }

        let value: Value = match serde_json::from_str(&response.body) {
            Ok(value) => value,
            Err(_) => {
                return Err(self.unconfirmed_publish(
                    container_id,
                    format!(
                        "media_publish for container {container_id} answered {} with a body that \
                         is not JSON ({}); Meta may have published it.",
                        response.status,
                        head(&response.body)
                    ),
                ))
            }
        };
        match self.required_string(&value, "id", Stage::Publish) {
            Ok(media_id) => Ok(media_id),
            Err(_) => Err(self.unconfirmed_publish(
                container_id,
                format!(
                    "media_publish for container {container_id} answered {} without a media id \
                     ({}); Meta may have published it.",
                    response.status,
                    head(&response.body)
                ),
            )),
        }
    }

    /// The `Unconfirmed` outcome for a `media_publish` that may have landed.
    fn unconfirmed_publish(&self, container_id: &str, detail: String) -> PublishError {
        PublishError::Unconfirmed(Unconfirmed::new(
            Platform::Instagram,
            Operation::PublishContainer,
            vec![Candidate::container(container_id)],
            Reconciliation::ReadContainerStatus {
                container_id: container_id.to_string(),
                url: self.container_status_url(container_id),
            },
            detail,
        ))
    }

    /// The bare status endpoint, with no query string.
    ///
    /// The query is added by the request, so building it into the URL as well
    /// produced `?fields=status_code&fields=status_code` (`C-12`) — Meta reads
    /// the first and ignores the second, which is why the duplicate was
    /// invisible until a wire test looked at the URL.
    fn container_status_endpoint(&self, container_id: &str) -> String {
        format!("{}/{container_id}", self.endpoints.graph)
    }

    /// The read-back URL a reconciliation record names, for a human or an agent
    /// to open. Display only — never sent as-is.
    fn container_status_url(&self, container_id: &str) -> String {
        format!(
            "{}/{container_id}?fields=status_code,status",
            self.endpoints.graph
        )
    }

    /// The `GET` that answers "what state is this container in?".
    async fn container_state(&self, container_id: &str) -> Result<ContainerState, PublishError> {
        let request = HttpRequest::get(self.container_status_endpoint(container_id), {
            let mut query = vec![("fields".to_string(), "status_code,status".to_string())];
            query.push((
                "access_token".to_string(),
                self.credentials.access_token.clone(),
            ));
            query
        });
        let value = self.send_json(Stage::PollStatus, request).await?;
        Ok(read_container_state(&value))
    }

    /// Finish a publish that came back [`PublishError::Unconfirmed`].
    ///
    /// Reads the container back **first**, and publishes only when that read-back
    /// proves the container never produced a post. This is the only correct order:
    /// `media_publish` has no idempotency key, so publishing before checking is
    /// exactly how a lost response becomes two posts.
    ///
    /// Every documented state is handled (`C-12`):
    ///
    /// * `PUBLISHED` — Meta published it and we never saw the answer. The
    ///   container id is the handle we have; the media id has to be looked up, so
    ///   it is reported as unknown rather than invented.
    /// * `FINISHED` — ready but not published, so publish exactly once.
    /// * `IN_PROGRESS` — still transcoding; poll to the bound, then publish.
    /// * `ERROR` / `EXPIRED` — terminal, and provably never published.
    /// * anything else, or a failed read — the outcome stays unconfirmed.
    pub async fn resume_publish(
        &self,
        unresolved: &Unconfirmed,
    ) -> Result<PublishReceipt, PublishError> {
        if unresolved.platform != Platform::Instagram {
            return Err(PublishError::CannotReconcile {
                detail: format!(
                    "the outcome belongs to {}, not Instagram",
                    unresolved.platform.label()
                ),
            });
        }
        let Some(container_id) = unresolved.container_id().map(ToOwned::to_owned) else {
            return Err(PublishError::CannotReconcile {
                detail: "the unconfirmed outcome does not name a media container".to_string(),
            });
        };

        match self.container_state(&container_id).await? {
            ContainerState::Published => Ok(PublishReceipt {
                media_id: None,
                container_id,
                status_polls: 1,
            }),
            ContainerState::Finished => {
                let media_id = self.publish_container(&container_id).await?;
                Ok(PublishReceipt {
                    media_id: Some(media_id),
                    container_id,
                    status_polls: 1,
                })
            }
            ContainerState::InProgress { .. } => {
                let polls = self.poll_container(&container_id).await?;
                let media_id = self.publish_container(&container_id).await?;
                Ok(PublishReceipt {
                    media_id: Some(media_id),
                    container_id,
                    status_polls: polls,
                })
            }
            ContainerState::Error { detail } => Err(PublishError::ContainerFailed { detail }),
            ContainerState::Expired { detail } => Err(PublishError::ContainerExpired { detail }),
            ContainerState::Unknown { raw } => Err(PublishError::Unconfirmed(Unconfirmed::new(
                Platform::Instagram,
                Operation::PublishContainer,
                vec![Candidate::container(&container_id)],
                Reconciliation::ReadContainerStatus {
                    container_id: container_id.clone(),
                    url: self.container_status_url(&container_id),
                },
                format!(
                    "container {container_id} reported the unrecognised state {raw:?}, so \
                         whether it was published cannot be decided here."
                ),
            ))),
        }
    }

    /// Stream a local file to the resumable upload endpoint.
    ///
    /// The descriptor is held open for the whole upload and read one chunk at a
    /// time, so a 1 GB Reel is a 8 MiB buffer rather than a 1 GB allocation
    /// (`H-11`). A failed chunk is recovered by asking the endpoint for its own
    /// offset (`GET <rupload_uri>`) instead of resending from a guess (`C-12`,
    /// `H-05`).
    async fn upload_file(
        &self,
        container: &Container,
        file: &mut tokio::fs::File,
        total_bytes: u64,
    ) -> Result<(), PublishError> {
        let uri = container
            .uri
            .clone()
            .unwrap_or_else(|| format!("{}/{}", self.endpoints.rupload, container.id));
        let chunk = u64::try_from(self.policy.chunk_bytes.max(1)).unwrap_or(u64::MAX);

        let mut offset: u64 = 0;
        let mut consecutive_failures: u32 = 0;
        let mut rewinds: u32 = 0;

        while offset < total_bytes {
            let length = (total_bytes - offset).min(chunk);
            let buffer = read_exact_at(file, offset, length).await?;

            let headers = vec![
                (
                    "Authorization".to_string(),
                    format!("OAuth {}", self.credentials.access_token),
                ),
                ("offset".to_string(), offset.to_string()),
                ("file_size".to_string(), total_bytes.to_string()),
                (
                    "Content-Type".to_string(),
                    "application/octet-stream".to_string(),
                ),
            ];
            let request = HttpRequest::post_bytes(uri.clone(), headers, buffer);

            let failure = match self.transport.send(&request).await {
                Ok(response) => match self.upload_answer(&response) {
                    Ok(()) => {
                        offset += length;
                        consecutive_failures = 0;
                        continue;
                    }
                    Err(failure) => failure,
                },
                Err(error) => UploadFailure::Retriable {
                    detail: format!("{}: {}", error.kind.as_str(), error.message),
                },
            };

            match failure {
                UploadFailure::Fatal(error) => return Err(error),
                UploadFailure::Retriable { detail } => {
                    consecutive_failures += 1;
                    if consecutive_failures >= MAX_CHUNK_RETRIES {
                        return Err(PublishError::UploadRejected {
                            detail: format!(
                                "the upload of container {} failed {consecutive_failures} times \
                                 at offset {offset} of {total_bytes}: {detail}",
                                container.id
                            ),
                            retriable: true,
                        });
                    }
                    self.clock.sleep_ms(backoff_ms(consecutive_failures)).await;
                    // Ask the server where it actually is. A chunk that was
                    // accepted before the connection broke must not be resent,
                    // and a chunk that was not must not be skipped.
                    match self.upload_offset(&uri).await {
                        Ok(server_offset) => {
                            if server_offset > total_bytes {
                                return Err(PublishError::UploadRejected {
                                    detail: format!(
                                        "the upload endpoint reported offset {server_offset}, \
                                         past the file's {total_bytes} bytes"
                                    ),
                                    retriable: false,
                                });
                            }
                            if server_offset == total_bytes {
                                // The final byte arrived; the answer was lost.
                                // The upload is complete, so there is nothing
                                // left to send.
                                return Ok(());
                            }
                            if server_offset > offset {
                                consecutive_failures = 0;
                            } else if server_offset < offset {
                                rewinds += 1;
                                if rewinds > MAX_RUPLOAD_REWINDS {
                                    return Err(PublishError::UploadRejected {
                                        detail: format!(
                                            "the upload endpoint rewound {rewinds} times (to \
                                             offset {server_offset} from {offset}); the file is \
                                             changing underneath the upload"
                                        ),
                                        retriable: false,
                                    });
                                }
                            }
                            offset = server_offset;
                        }
                        Err(error) => {
                            // The probe itself failed: keep the current offset and
                            // let the retry budget decide.
                            if consecutive_failures >= MAX_CHUNK_RETRIES {
                                return Err(error);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Judge one chunk's answer.
    ///
    /// A 2xx is **not** success on this endpoint: Meta answers 2xx with
    /// `debug_info` (and `success` absent or `false`) for a rejected chunk. A
    /// non-retriable rejection is fatal; a retriable one goes through the offset
    /// recovery path.
    fn upload_answer(
        &self,
        response: &crate::transport::HttpResponse,
    ) -> Result<(), UploadFailure> {
        let outcome = classify::classify(response);
        if !outcome.is_success() {
            if outcome.is_transient() {
                return Err(UploadFailure::Retriable {
                    detail: format!("{}: {}", outcome.label(), outcome.user_message()),
                });
            }
            return Err(UploadFailure::Fatal(PublishError::Response {
                stage: Stage::UploadMedia,
                outcome,
            }));
        }

        let value: Value = match serde_json::from_str(&response.body) {
            Ok(value) => value,
            Err(_) => {
                return Err(UploadFailure::Fatal(PublishError::UploadRejected {
                    detail: format!(
                        "the upload endpoint answered {} with a body that is not JSON ({}), so \
                         the chunk cannot be confirmed",
                        response.status,
                        head(&response.body)
                    ),
                    retriable: false,
                }))
            }
        };

        let rejected = value.get("debug_info").is_some()
            || value.get("success").and_then(Value::as_bool) != Some(true);
        if !rejected {
            return Ok(());
        }

        let retriable = value
            .pointer("/debug_info/retriable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let detail = value
            .pointer("/debug_info/message")
            .and_then(Value::as_str)
            .map_or_else(|| head(&response.body), ToString::to_string);
        if retriable {
            Err(UploadFailure::Retriable { detail })
        } else {
            Err(UploadFailure::Fatal(PublishError::UploadRejected {
                detail,
                retriable: false,
            }))
        }
    }

    /// `GET <rupload_uri>` — Meta's documented offset probe.
    async fn upload_offset(&self, uri: &str) -> Result<u64, PublishError> {
        let request = HttpRequest::get(uri.to_string(), Vec::new());
        // The probe authenticates with a header, not a query parameter.
        let request = HttpRequest {
            headers: vec![(
                "Authorization".to_string(),
                format!("OAuth {}", self.credentials.access_token),
            )],
            ..request
        };
        let response =
            self.transport
                .send(&request)
                .await
                .map_err(|error| PublishError::Transport {
                    stage: Stage::UploadMedia,
                    detail: format!("offset probe failed: {}", error.message),
                })?;
        let outcome = classify::classify(&response);
        if !outcome.is_success() {
            return Err(PublishError::Response {
                stage: Stage::UploadMedia,
                outcome,
            });
        }
        let value: Value =
            serde_json::from_str(&response.body).map_err(|_| PublishError::MalformedBody {
                stage: Stage::UploadMedia,
                detail: head(&response.body),
            })?;
        value
            .get("offset")
            .and_then(Value::as_u64)
            .ok_or_else(|| PublishError::MissingField {
                stage: Stage::UploadMedia,
                field: "offset",
                body: head(&value.to_string()),
            })
    }

    /// Poll a container until it is ready, or report why it never will be.
    async fn poll_container(&self, container_id: &str) -> Result<u32, PublishError> {
        let started = self.clock.now_ms();
        let mut attempts: u32 = 0;

        loop {
            attempts += 1;
            let state = self.container_state(container_id).await?;

            match state {
                ContainerState::Finished => return Ok(attempts),
                ContainerState::Published => {
                    return Err(PublishError::AlreadyPublished {
                        container_id: container_id.to_string(),
                    })
                }
                ContainerState::Error { detail } => {
                    return Err(PublishError::ContainerFailed { detail })
                }
                ContainerState::Expired { detail } => {
                    return Err(PublishError::ContainerExpired { detail })
                }
                ContainerState::InProgress { .. } | ContainerState::Unknown { .. } => {}
            }

            let elapsed = self.clock.now_ms().saturating_sub(started);
            if attempts >= self.policy.poll.max_attempts
                || elapsed.saturating_add(self.policy.poll.interval_ms)
                    > self.policy.poll.max_total_ms
            {
                return Err(PublishError::StatusPollTimeout {
                    attempts,
                    elapsed_ms: elapsed,
                    container_id: container_id.to_string(),
                });
            }
            self.clock.sleep_ms(self.policy.poll.interval_ms).await;
        }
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
        serde_json::from_str(&response.body).map_err(|_| PublishError::MalformedBody {
            stage,
            detail: head(&response.body),
        })
    }

    fn with_token(&self, params: Vec<(String, String)>) -> Vec<(String, String)> {
        let mut form = params;
        form.push((
            "access_token".to_string(),
            self.credentials.access_token.clone(),
        ));
        form
    }

    fn required_string(
        &self,
        value: &Value,
        field: &'static str,
        stage: Stage,
    ) -> Result<String, PublishError> {
        value
            .get(field)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| PublishError::MissingField {
                stage,
                field,
                body: head(&value.to_string()),
            })
    }
}

/// Why one chunk did not land.
enum UploadFailure {
    /// Worth another attempt (after asking the server for its offset).
    Retriable { detail: String },
    /// Not worth another attempt.
    Fatal(PublishError),
}

/// Read exactly `length` bytes at `offset` from a held descriptor.
///
/// A short read is a failure, never a smaller chunk: a 0-byte `APPEND` is
/// accepted by the endpoint and silently advances nothing, which turns a
/// truncated file into an infinite loop (`L-04`).
async fn read_exact_at(
    file: &mut tokio::fs::File,
    offset: u64,
    length: u64,
) -> Result<Vec<u8>, PublishError> {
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

/// Exponential backoff for a failed chunk, capped so a long upload still moves.
fn backoff_ms(attempt: u32) -> u64 {
    let exponent = attempt.saturating_sub(1).min(5);
    (1_000u64 << exponent).min(30_000)
}

/// The container's state, from whatever shape the payload used.
fn read_container_state(value: &Value) -> ContainerState {
    let raw = container_status(value);
    match raw.as_str() {
        "FINISHED" => ContainerState::Finished,
        "PUBLISHED" => ContainerState::Published,
        "ERROR" => ContainerState::Error {
            detail: container_detail(value),
        },
        "EXPIRED" => ContainerState::Expired {
            detail: container_detail(value),
        },
        "IN_PROGRESS" => ContainerState::InProgress { raw },
        "" => ContainerState::Unknown {
            raw: "absent".to_string(),
        },
        _ => ContainerState::Unknown { raw },
    }
}

/// The container's `status_code`, whatever shape the payload used.
fn container_status(value: &Value) -> String {
    value
        .get("status_code")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("status")
                .and_then(|status| status.get("video_status"))
                .and_then(Value::as_str)
        })
        .or_else(|| value.get("status").and_then(Value::as_str))
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase()
}

/// Meta's own words for a failed container, if it gave any.
fn container_detail(value: &Value) -> String {
    value
        .get("status")
        .and_then(|status| status.get("error_message"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            value
                .get("status")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| head(&value.to_string()))
}

/// Whether a source is a local file that names a still image.
fn is_local_image(source: &MediaSource) -> bool {
    source.local_path().is_some_and(limits::is_image_path)
}

/// Whether a URL names a video by its extension.
///
/// A URL carries no container metadata we can read without fetching it, so the
/// extension is the only hint available. An unrecognised URL is treated as an
/// image — the shape that needs no `media_type` — and if it is really a video,
/// Meta answers honestly instead of this crate guessing further.
fn is_video_url(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or(url);
    let path = path.split('#').next().unwrap_or(path);
    let suffix = path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(suffix.as_str(), "mp4" | "mov" | "m4v")
}

/// The redacted rendering of a status URL, for a message that names it.
///
/// Exposed because a reconciliation record carries the URL and a surface may
/// print it; the token is a query parameter on the Graph API, so it must never
/// survive.
#[must_use]
pub fn redacted_status_url(url: &str) -> String {
    redact_url(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_never_render_their_token() {
        let credentials = Credentials::new("SECRET-TOKEN", "17841400000000000");
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(rendered.contains("17841400000000000"), "{rendered}");
    }

    #[test]
    fn a_container_state_covers_every_documented_value() {
        let state = |body: &str| read_container_state(&serde_json::from_str(body).unwrap());
        assert_eq!(
            state(r#"{"status_code":"FINISHED"}"#),
            ContainerState::Finished
        );
        assert_eq!(
            state(r#"{"status_code":"PUBLISHED"}"#),
            ContainerState::Published
        );
        assert!(matches!(
            state(r#"{"status_code":"IN_PROGRESS"}"#),
            ContainerState::InProgress { .. }
        ));
        assert!(matches!(
            state(r#"{"status_code":"ERROR","status":"processing failed"}"#),
            ContainerState::Error { .. }
        ));
        assert!(matches!(
            state(r#"{"status_code":"EXPIRED"}"#),
            ContainerState::Expired { .. }
        ));
        assert!(matches!(
            state(r#"{"status_code":"SOMETHING_NEW"}"#),
            ContainerState::Unknown { .. }
        ));
        assert!(matches!(
            state(r#"{"id":"1"}"#),
            ContainerState::Unknown { .. }
        ));
    }

    #[test]
    fn a_terminal_state_is_recognised() {
        assert!(ContainerState::Finished.is_terminal());
        assert!(ContainerState::Published.is_terminal());
        assert!(ContainerState::Error {
            detail: String::new()
        }
        .is_terminal());
        assert!(ContainerState::Expired {
            detail: String::new()
        }
        .is_terminal());
        assert!(!ContainerState::InProgress {
            raw: "IN_PROGRESS".to_string()
        }
        .is_terminal());
        assert!(!ContainerState::Unknown {
            raw: "?".to_string()
        }
        .is_terminal());
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        assert_eq!(backoff_ms(1), 1_000);
        assert_eq!(backoff_ms(2), 2_000);
        assert_eq!(backoff_ms(3), 4_000);
        assert_eq!(backoff_ms(6), 30_000);
        assert_eq!(backoff_ms(60), 30_000);
    }

    #[test]
    fn a_video_url_is_recognised_by_its_extension() {
        assert!(is_video_url("https://cdn.example.com/a.mp4"));
        assert!(is_video_url("https://cdn.example.com/a.MOV?x=1"));
        assert!(!is_video_url("https://cdn.example.com/a.jpg"));
        assert!(!is_video_url("https://cdn.example.com/a"));
    }
}
