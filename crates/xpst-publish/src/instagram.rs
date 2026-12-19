//! The Instagram [`DestinationPublisher`]: Meta's container → publish sequence
//! behind the pipeline's provider boundary.
//!
//! Design §4.1. What this module is, and is not:
//!
//! * **It is an adapter, not a pipeline.** The pipeline owns the order (limits
//!   decision → provider call → honest outcome → state write) and the retry
//!   budget. This module translates one [`DestinationIntent`] into one
//!   `xpst-provider-instagram` publish and translates the answer back into
//!   exactly one [`ProviderOutcome`]. It never decides whether to publish.
//! * **It refuses honestly, before any network call.** Instagram's Graph API
//!   cannot take a text post at all, and it cannot take a *local* feed image —
//!   Meta fetches the picture from a public URL itself. Both are refusals with a
//!   code and a sentence that names the alternative, not a failure after an
//!   upload.
//! * **It never claims what Meta did not confirm.** `Published` only when
//!   `media_publish` returned a media id; `Unconfirmed` when the request may
//!   have landed (carrying the container id, which is what a read-back needs);
//!   `RateLimited` when Meta said so, with the declared window.
//!
//! # Async, with no `spawn_blocking`
//!
//! `xpst-provider-instagram` is native async (M1.2): its transport is
//! `reqwest`'s async client and its container poll is a cancellable
//! `tokio::time::sleep`. So this adapter awaits the publisher directly — no
//! blocking pool, no five-minute thread that cannot be interrupted. That is the
//! difference from the X adapter, whose requests are fast and whose seam is
//! still synchronous.
//!
//! # Sibling isolation (`C-12`)
//!
//! A multi-destination run must not lose its other destinations because
//! Instagram is unconfigured. [`live_publisher`] therefore returns a
//! **configured-but-refusing** adapter when the credential is missing: the
//! publish answers `Refused { NotConfigured }` for Instagram alone, and the
//! Bluesky/YouTube/X rows still publish. Returning `Err` from the factory would
//! abort the whole run.
//!
//! # What is deliberately different from the shipped engine
//!
//! * **A local feed image is refused at planning time.** Python attempts the
//!   upload and reports the platform's error; the refusal here names the fix
//!   (`instagram.image.needs_public_url`) before anything is sent.
//! * **A status timeout is `Unconfirmed`, not a failure.** The container is
//!   still valid for 24 hours, so the honest outcome keeps the destination
//!   resumable instead of re-uploading the video.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent};
use xpst_pipeline::outcome::FailureClass;
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome, ReconcileOutcome};
use xpst_provider_instagram::{
    CarouselItem, Clock, Credentials, Endpoints, InstagramPost, MediaMeasurements, MediaSource,
    Policy, PublishError, PublishRequest, Publisher, Refusal, ResponseOutcome, SystemClock,
    Transport, Unconfirmed,
};

/// The platform id this adapter publishes to.
pub const PLATFORM: &str = "instagram";

/// The sentence a surface serves when the credential is missing.
///
/// Instagram publishing needs a professional account and a Meta app with
/// `instagram_content_publish`; there is no self-serve path, so the message
/// names the two things a person has to arrange.
pub const NOT_CONFIGURED: &str = "INSTAGRAM_NOT_CONFIGURED: Instagram publishing needs an \
                                  Instagram professional account and a Meta app with \
                                  instagram_content_publish. Set accounts.instagram.user_id and \
                                  store instagram_graph_token, then retry.";

/// The sentence a surface serves when the token is present but the account id is
/// not.
pub const MISSING_USER_ID: &str = "INSTAGRAM_NOT_CONFIGURED: accounts.instagram.user_id is \
                                   empty, so there is no professional account to publish as.";

/// The Instagram destination, as the pipeline sees it.
///
/// Generic over the transport and clock so the same adapter runs against the
/// live HTTP stack and against a scripted fake with no code path difference.
/// Both are `Arc` because the pipeline holds the adapter behind a
/// `Box<dyn DestinationPublisher>` and may clone it.
pub struct InstagramPublisherAdapter<T: Transport, C: Clock> {
    transport: Arc<T>,
    clock: Arc<C>,
    credentials: Option<Credentials>,
    endpoints: Endpoints,
    policy: Policy,
    /// Why this adapter cannot publish, when it cannot. A configured-but-refusing
    /// adapter carries the sentence here instead of failing construction.
    unavailable: Option<String>,
}

impl<T: Transport, C: Clock> Clone for InstagramPublisherAdapter<T, C> {
    fn clone(&self) -> Self {
        Self {
            transport: Arc::clone(&self.transport),
            clock: Arc::clone(&self.clock),
            credentials: self.credentials.clone(),
            endpoints: self.endpoints.clone(),
            policy: self.policy,
            unavailable: self.unavailable.clone(),
        }
    }
}

impl<T: Transport, C: Clock> InstagramPublisherAdapter<T, C> {
    /// Wrap a transport, a clock and the credentials.
    #[must_use]
    pub fn new(transport: T, clock: C, credentials: Credentials) -> Self {
        Self {
            transport: Arc::new(transport),
            clock: Arc::new(clock),
            credentials: Some(credentials),
            endpoints: Endpoints::default(),
            policy: Policy::default(),
            unavailable: None,
        }
    }

    /// An adapter that refuses every publish with `reason`.
    ///
    /// This is what a multi-destination run gets when Instagram is
    /// unconfigured: the destination reports its own refusal and the siblings
    /// still publish (`C-12`).
    #[must_use]
    pub fn unavailable(transport: T, clock: C, reason: impl Into<String>) -> Self {
        Self {
            transport: Arc::new(transport),
            clock: Arc::new(clock),
            credentials: None,
            endpoints: Endpoints::default(),
            policy: Policy::default(),
            unavailable: Some(reason.into()),
        }
    }

    /// Point the client at another host pair (a test's fake, or a proxy).
    #[must_use]
    pub fn with_endpoints(mut self, endpoints: Endpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// Adjust the poll and chunk policy.
    #[must_use]
    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    /// Why this adapter cannot publish, when it cannot.
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    /// The publisher for one call, or the refusal that replaces it.
    fn publisher(&self) -> Result<Publisher<'_, T, C>, Refusal> {
        if let Some(reason) = &self.unavailable {
            return Err(Refusal::new("instagram.not_configured", reason.clone()));
        }
        let Some(credentials) = &self.credentials else {
            return Err(Refusal::new("instagram.not_configured", NOT_CONFIGURED));
        };
        Ok(Publisher::new(&*self.transport, &*self.clock, credentials)
            .with_endpoints(self.endpoints.clone())
            .with_policy(self.policy))
    }

    /// Translate one intent into a publish request, or the refusal that stops it.
    ///
    /// Pure: no network, no file read beyond a `metadata` call the limits layer
    /// makes for a local file's size.
    fn request_for(&self, intent: &DestinationIntent) -> Result<PublishRequest, Refusal> {
        let caption = intent.caption.clone();
        let post =
            match intent.content_type {
                xpst_core::content::ContentType::Text => return Err(Refusal::new(
                    "instagram.text.unsupported",
                    "Instagram's Graph API has no text-only post: every post needs an image, a \
                     video or a carousel. Add media, or publish the text somewhere else.",
                )),
                xpst_core::content::ContentType::Thread => return Err(Refusal::new(
                    "instagram.thread.unsupported",
                    "Instagram's Graph API has no thread post. Publish a single Reel or carousel.",
                )),
                xpst_core::content::ContentType::Image => {
                    let Some(first) = intent.media.first() else {
                        return Err(Refusal::new(
                            "instagram.media.missing",
                            "an image post needs a media item, and this intent carries none.",
                        ));
                    };
                    let source = source_for(&first.path)?;
                    // A local image is refused here, before any request: Meta
                    // fetches feed images from a public URL and cannot take bytes.
                    if let Some(refusal) =
                        xpst_provider_instagram::capability::local_image_refusal(&source)
                    {
                        return Err(refusal);
                    }
                    InstagramPost::Image {
                        source,
                        measurements: measurements_for(&first.path),
                    }
                }
                xpst_core::content::ContentType::Video => {
                    let Some(first) = intent.media.first() else {
                        return Err(Refusal::new(
                            "instagram.media.missing",
                            "a Reel needs a media file, and this intent carries none.",
                        ));
                    };
                    InstagramPost::Reel {
                        source: source_for(&first.path)?,
                        measurements: measurements_for(&first.path),
                    }
                }
                xpst_core::content::ContentType::Carousel => {
                    if intent.media.is_empty() {
                        return Err(Refusal::new(
                        "instagram.media.missing",
                        "a carousel needs at least two media items, and this intent carries none.",
                    ));
                    }
                    let mut items = Vec::with_capacity(intent.media.len());
                    for media in &intent.media {
                        let source = source_for(&media.path)?;
                        // Any local image child is refused before child 0 is
                        // created, so no orphaned containers are left behind.
                        if let Some(refusal) =
                            xpst_provider_instagram::capability::local_image_refusal(&source)
                        {
                            return Err(refusal);
                        }
                        items.push(CarouselItem::new(source, measurements_for(&media.path)));
                    }
                    InstagramPost::Carousel { items }
                }
            };

        Ok(PublishRequest {
            caption,
            post,
            // The pipeline's limits gate has already made the pacing decision;
            // this field is the caller's own count, which the adapter does not
            // have. `0` means "nothing known", and the gate is the authority.
            posts_in_last_24h: 0,
        })
    }
}

/// The media source for one intent item.
///
/// A path that parses as an `http(s)` URL is a public URL Meta fetches; anything
/// else is a local file. The distinction is the transport decision, so it is
/// made once, here.
fn source_for(path: &str) -> Result<MediaSource, Refusal> {
    let expanded = xpst_config::expand_home(path);
    if expanded.starts_with("http://") || expanded.starts_with("https://") {
        return Ok(MediaSource::PublicUrl(expanded));
    }
    Ok(MediaSource::LocalFile(PathBuf::from(expanded)))
}

/// What the intent knows about one item, measured.
///
/// The pipeline's `MediaRef` carries a content hash but no probe, so the
/// measurements are empty here and the limits layer fills the byte count from
/// the file's own metadata. A duration or aspect check therefore only runs when
/// a caller supplies one — which is the honest behaviour: refusing on an
/// invented number is worse than letting Meta answer.
fn measurements_for(_path: &str) -> MediaMeasurements {
    MediaMeasurements::default()
}

/// The `ProviderOutcome` for one `PublishError`.
///
/// The mapping is the whole contract of this module: a caller branches on the
/// outcome, so a lost answer must never be reported as a failure (that invites
/// the retry that duplicates the post) and a refusal must never be reported as
/// a failure (nothing was sent).
fn outcome_for(error: PublishError) -> ProviderOutcome {
    match error {
        PublishError::Refused(refusal) => ProviderOutcome::Refused {
            code: refusal.code.to_owned(),
            detail: refusal.message,
        },
        // The request was written and the answer was lost: Meta may have
        // published it. Carries the container id, which is what a read-back
        // needs.
        PublishError::Unconfirmed(unconfirmed) => ProviderOutcome::Unknown {
            detail: unconfirmed.detail.clone(),
            code: Some("INSTAGRAM_PUBLISH_UNCONFIRMED".to_owned()),
            metadata: unconfirmed_metadata(&unconfirmed),
        },
        // A status timeout is the same shape: the container exists and may still
        // finish, so re-uploading would be a second post.
        PublishError::StatusPollTimeout {
            attempts,
            elapsed_ms,
            container_id,
        } => {
            let mut metadata = serde_json::Map::new();
            metadata.insert("container_id".to_owned(), serde_json::json!(container_id));
            metadata.insert("status_polls".to_owned(), serde_json::json!(attempts));
            metadata.insert("elapsed_ms".to_owned(), serde_json::json!(elapsed_ms));
            ProviderOutcome::Unknown {
                detail: format!(
                    "container {container_id} was still processing after {attempts} checks \
                     ({elapsed_ms} ms). It is valid for 24 hours, so it can be resumed — \
                     publishing it again would create a second post."
                ),
                code: Some("INSTAGRAM_STATUS_TIMEOUT".to_owned()),
                metadata,
            }
        }
        PublishError::Response { outcome, .. } => {
            // The label is read before the match moves the detail out.
            let label = outcome.label();
            match outcome {
                ResponseOutcome::RateLimited {
                    retry_after_seconds,
                    detail,
                } => {
                    let retry_after_ms = retry_after_seconds
                        .and_then(|seconds| i64::try_from(seconds).ok())
                        .map(|seconds| seconds.saturating_mul(1000));
                    let mut metadata = serde_json::Map::new();
                    metadata.insert("code".to_owned(), serde_json::json!("rate_limited"));
                    metadata.insert(
                        "retry_after_s".to_owned(),
                        serde_json::json!(retry_after_seconds),
                    );
                    ProviderOutcome::RateLimited {
                        retry_after_ms,
                        detail,
                        metadata,
                    }
                }
                // A challenge, a policy block, a login wall and an auth refusal all
                // need a human: retrying reproduces them. The pipeline's
                // `FailureClass` has no `NeedsReauth` variant (the canonical
                // contract's does, and M1.5 retires this trait), so the class is
                // `Permanent` and the *code* is what tells a caller to prompt for
                // re-authentication.
                ResponseOutcome::ChallengeRequired { detail }
                | ResponseOutcome::FeedbackRequired { detail }
                | ResponseOutcome::LoginWall { detail }
                | ResponseOutcome::AuthRejected { detail, .. } => ProviderOutcome::Failed {
                    class: FailureClass::Permanent,
                    code: label.to_owned(),
                    detail,
                    metadata: serde_json::json!({ "code": label, "needs_reauth": true }),
                    declared_retryable: false,
                },
                // A transient failure on a read is retryable; on `media_publish` the
                // publisher already turned it into `Unconfirmed`, so reaching here
                // means nothing was published.
                other => {
                    let retryable = other.is_transient();
                    ProviderOutcome::Failed {
                        class: if retryable {
                            FailureClass::Retryable
                        } else {
                            FailureClass::Permanent
                        },
                        code: other.label().to_owned(),
                        detail: other.user_message(),
                        metadata: serde_json::json!({ "code": other.label() }),
                        declared_retryable: retryable,
                    }
                }
            }
        }
        // A transport failure at a stage that cannot have produced a post.
        PublishError::Transport { stage, detail } => ProviderOutcome::Failed {
            class: FailureClass::Retryable,
            code: "instagram.transport".to_owned(),
            detail: format!("Instagram gave no answer at {stage}: {detail}"),
            metadata: serde_json::json!({ "stage": stage.to_string() }),
            declared_retryable: true,
        },
        PublishError::MediaIo { detail } => ProviderOutcome::Failed {
            class: FailureClass::Retryable,
            code: "instagram.media_io".to_owned(),
            detail,
            metadata: serde_json::json!({ "code": "instagram.media_io" }),
            declared_retryable: true,
        },
        PublishError::UploadRejected { detail, retriable } => ProviderOutcome::Failed {
            class: if retriable {
                FailureClass::Retryable
            } else {
                FailureClass::Permanent
            },
            code: "instagram.upload_rejected".to_owned(),
            detail,
            metadata: serde_json::json!({ "code": "instagram.upload_rejected" }),
            declared_retryable: retriable,
        },
        other => {
            let code = other.code().to_owned();
            let retryable = other.is_retryable();
            ProviderOutcome::Failed {
                class: if retryable {
                    FailureClass::Retryable
                } else {
                    FailureClass::Permanent
                },
                code: code.clone(),
                detail: other.to_string(),
                metadata: serde_json::json!({ "code": code }),
                declared_retryable: retryable,
            }
        }
    }
}

/// The uploader's own metadata for an unconfirmed attempt.
fn unconfirmed_metadata(unconfirmed: &Unconfirmed) -> serde_json::Map<String, serde_json::Value> {
    let mut metadata = serde_json::Map::new();
    if let Some(container_id) = unconfirmed.container_id() {
        metadata.insert("container_id".to_owned(), serde_json::json!(container_id));
    }
    metadata.insert(
        "operation".to_owned(),
        serde_json::json!(unconfirmed.operation.as_str()),
    );
    metadata
}

/// Known-id readback + delete wiring (M1.3 chunk C6).
///
/// The pipeline trait has no delete method yet (surface wiring is
/// chunk C10), so these inherent methods expose the provider-level
/// operations on the adapter, mirroring the X adapter's C4 wiring.
/// Instagram is native async, so — unlike X — there is no
/// `spawn_blocking` boundary: the calls are awaited directly.
impl<T: Transport, C: Clock> InstagramPublisherAdapter<T, C> {
    /// Read back one known media id: Found / Absent / Unknown, mapped
    /// verbatim onto the pipeline's reconcile outcome. An unconfigured
    /// adapter cannot read back, so it answers `Unknown` — never
    /// `Absent`, which would invite a duplicate repost.
    pub async fn readback_known_id(&self, post_id: &str) -> ReconcileOutcome {
        let publisher = match self.publisher() {
            Ok(publisher) => publisher,
            Err(refusal) => return ReconcileOutcome::unknown(refusal.message),
        };
        match publisher.readback_media(post_id).await {
            xpst_provider_instagram::Readback::Found { post_id, url } => {
                ReconcileOutcome::Found { post_id, url }
            }
            xpst_provider_instagram::Readback::Absent => ReconcileOutcome::Absent,
            xpst_provider_instagram::Readback::Unknown { detail } => {
                ReconcileOutcome::unknown(detail)
            }
        }
    }

    /// Delete one known media id. Instagram's Graph API cannot delete
    /// published media, so the provider outcome is returned verbatim:
    /// `Unsupported` with the brief's sentence and zero HTTP requests,
    /// whether or not this adapter is configured. The local tombstone
    /// is the orchestration's separate write (chunk C10).
    pub async fn delete_known_id(&self, post_id: &str) -> xpst_provider_instagram::DeleteOutcome {
        match self.publisher() {
            Ok(publisher) => publisher.delete_media(post_id),
            Err(_) => xpst_provider_instagram::unsupported_delete(),
        }
    }
}

#[async_trait]
impl<T, C> DestinationPublisher for InstagramPublisherAdapter<T, C>
where
    T: Transport + Send + Sync + 'static,
    C: Clock + Send + Sync + 'static,
{
    fn platform(&self) -> &str {
        PLATFORM
    }

    async fn publish(&self, intent: &DestinationIntent) -> ProviderOutcome {
        // ── The adapter-side content check (design §4.1) ───────────────────
        //
        // Refusing here rather than trusting the route planner is the second
        // check: a caller that bypassed the plan still cannot publish a text
        // post to Instagram.
        let request = match self.request_for(intent) {
            Ok(request) => request,
            Err(refusal) => {
                return ProviderOutcome::Refused {
                    code: refusal.code.to_owned(),
                    detail: refusal.message,
                }
            }
        };

        let publisher = match self.publisher() {
            Ok(publisher) => publisher,
            Err(refusal) => {
                return ProviderOutcome::Refused {
                    code: refusal.code.to_owned(),
                    detail: refusal.message,
                }
            }
        };

        // The publisher's own preflight is the third check: it enforces the
        // caption, hashtag, mention, carousel and media limits with the same
        // code path a surface's preflight uses.
        if let Err(refusal) = publisher.preflight(&request) {
            return ProviderOutcome::Refused {
                code: refusal.code.to_owned(),
                detail: refusal.message,
            };
        }

        match publisher.publish(request).await {
            Ok(receipt) => {
                // The media id is what a surface records; when the publish was
                // proven by the container's own `PUBLISHED` status the id has to
                // be looked up, so the container id is the handle.
                let post_id = receipt
                    .media_id
                    .clone()
                    .unwrap_or_else(|| receipt.container_id.clone());
                let mut metadata = serde_json::Map::new();
                metadata.insert(
                    "container_id".to_owned(),
                    serde_json::json!(receipt.container_id),
                );
                metadata.insert(
                    "status_polls".to_owned(),
                    serde_json::json!(receipt.status_polls),
                );
                if let Some(media_id) = &receipt.media_id {
                    metadata.insert("media_id".to_owned(), serde_json::json!(media_id));
                }
                ProviderOutcome::Published {
                    post_id,
                    // The permalink is a read-back (M1.3); a confirmed publish
                    // must not be downgraded because a second call failed.
                    url: None,
                    cid: receipt.media_id,
                    handle: None,
                    metadata,
                }
            }
            Err(error) => outcome_for(error),
        }
    }

    /// Read back whether an `Unconfirmed` attempt landed.
    ///
    /// `resume_publish` reads the container **first** and publishes only when
    /// that read-back proves the container never produced a post — the only
    /// correct order, because `media_publish` has no idempotency key.
    async fn reconcile(&self, key: &DeliveryKey) -> ReconcileOutcome {
        let _ = key;
        ReconcileOutcome::unknown(
            "instagram reconciliation needs the unconfirmed outcome's container id; the delivery \
             key alone does not name one",
        )
    }
}

/// The live adapter's concrete type.
pub type LivePublisher = InstagramPublisherAdapter<
    xpst_provider_instagram::HttpTransport<xpst_provider::http::ReqwestAdapter>,
    SystemClock,
>;

/// Build the live adapter for a configured account.
///
/// `user_id` and `access_token` are the two halves the Graph API needs. A
/// missing one produces a **configured-but-refusing** adapter rather than an
/// error, so a multi-destination run keeps its other destinations (`C-12`).
pub fn live_publisher(user_id: &str, access_token: &str) -> LivePublisher {
    let transport = match xpst_provider_instagram::HttpTransport::live() {
        Ok(transport) => transport,
        Err(error) => {
            return InstagramPublisherAdapter::unavailable(
                // A transport that cannot be built still has to exist for the
                // type; the adapter refuses before it is ever used.
                xpst_provider_instagram::HttpTransport::new(
                    xpst_provider::http::ReqwestAdapter::new(
                        &xpst_provider::http::ClientConfig::for_destination(),
                    )
                    .expect("the shared client policy builds"),
                ),
                SystemClock::new(),
                format!("INSTAGRAM_TRANSPORT_UNAVAILABLE: {error}"),
            );
        }
    };
    let clock = SystemClock::new();
    let user_id = user_id.trim();
    let access_token = access_token.trim();
    if user_id.is_empty() {
        return InstagramPublisherAdapter::unavailable(transport, clock, MISSING_USER_ID);
    }
    if access_token.is_empty() {
        return InstagramPublisherAdapter::unavailable(transport, clock, NOT_CONFIGURED);
    }
    InstagramPublisherAdapter::new(transport, clock, Credentials::new(access_token, user_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_post_is_refused_with_its_own_code() {
        let refusal = Refusal::new("instagram.text.unsupported", "no text posts");
        let outcome = outcome_for(PublishError::Refused(refusal));
        match outcome {
            ProviderOutcome::Refused { code, .. } => {
                assert_eq!(code, "instagram.text.unsupported")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_rate_limit_carries_its_window() {
        let outcome = outcome_for(PublishError::Response {
            stage: xpst_provider_instagram::Stage::Publish,
            outcome: ResponseOutcome::RateLimited {
                retry_after_seconds: Some(900),
                detail: "slow down".to_string(),
            },
        });
        match outcome {
            ProviderOutcome::RateLimited { retry_after_ms, .. } => {
                assert_eq!(retry_after_ms, Some(900_000))
            }
            other => panic!("expected a rate limit, got {other:?}"),
        }
    }

    #[test]
    fn a_challenge_needs_a_human() {
        let outcome = outcome_for(PublishError::Response {
            stage: xpst_provider_instagram::Stage::Publish,
            outcome: ResponseOutcome::ChallengeRequired {
                detail: "checkpoint".to_string(),
            },
        });
        match outcome {
            ProviderOutcome::Failed {
                class,
                metadata,
                declared_retryable,
                ..
            } => {
                assert_eq!(class, FailureClass::Permanent);
                assert!(!declared_retryable);
                assert_eq!(metadata["needs_reauth"], true);
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn a_status_timeout_is_unknown_not_failed() {
        let outcome = outcome_for(PublishError::StatusPollTimeout {
            attempts: 5,
            elapsed_ms: 240_000,
            container_id: "c1".to_string(),
        });
        match outcome {
            ProviderOutcome::Unknown { code, metadata, .. } => {
                assert_eq!(code.as_deref(), Some("INSTAGRAM_STATUS_TIMEOUT"));
                assert_eq!(metadata["container_id"], "c1");
            }
            other => panic!("expected an unknown outcome, got {other:?}"),
        }
    }

    #[test]
    fn a_public_url_path_is_a_url_and_a_local_path_is_a_file() {
        assert!(matches!(
            source_for("https://cdn.example.com/a.jpg").expect("source"),
            MediaSource::PublicUrl(_)
        ));
        assert!(matches!(
            source_for("/tmp/a.mp4").expect("source"),
            MediaSource::LocalFile(_)
        ));
    }
}
