//! The first real [`DestinationPublisher`]: Bluesky, over
//! `xpst-provider-bluesky`'s existing client.
//!
//! Design §5, Q4: Bluesky is the reference provider because it needs nothing
//! from a human but an app password, it has a real readback and a real delete,
//! and its record key is derived from content — so a retry after a lost answer
//! addresses the record the first attempt may already have written instead of
//! creating a second post.
//!
//! What this module is, and is not:
//!
//! * **It is an adapter, not a pipeline.** The pipeline owns the order (limits
//!   decision → provider call → honest outcome → state write) and the retry
//!   budget. This module translates one [`DestinationIntent`] into one Bluesky
//!   call and translates the answer back into exactly one
//!   [`ProviderOutcome`]. It never decides whether to publish.
//! * **It never claims what the PDS did not confirm.** `Published` only when the
//!   PDS returned a record URI; `Unconfirmed` when the request may have been
//!   written and the answer was lost; `RateLimited` when the PDS said so (with
//!   the `Retry-After` number, not just the sentence).
//! * **It is stateless about the record key.** The key is
//!   [`xpst_provider_bluesky::delivery_rkey`] over the delivery identity, so
//!   [`DestinationPublisher::reconcile`] can recompute the candidate AT-URI from
//!   the key alone — which is what makes "reconcile before retry" work across a
//!   process restart.
//!
//! ## The one deliberate divergence from the shipped engine
//!
//! Python's `BlueskyUploader._create_post` lets the PDS generate the record key
//! (`createRecord` with no `rkey`). That is exactly the shape design risk #10
//! names: a lost answer leaves no way to ask "did it land?", so the only
//! recovery is to publish again — a duplicate. This adapter supplies a
//! content-derived TID instead. The observable difference is that posting the
//! same text twice is one record rather than two, which is the trade the design
//! chose (and the reason `rkey.rs` exists). It is recorded in the parity ledger, removed in M0.2.

use async_trait::async_trait;
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent};
use xpst_pipeline::outcome::FailureClass;
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome, ReconcileOutcome};
use xpst_provider_bluesky::{
    delivery_rkey, AtUri, BlueskyCredentials, BlueskyProvider, BlueskyTransport, DeleteReport,
    FailureCode, ImageInput, PublishOutcome, Readback, ReadbackState, SessionStore, TransportError,
    BLUESKY_SESSION_KEY,
};

/// The platform id this adapter publishes to.
pub const PLATFORM: &str = "bluesky";

/// The Bluesky destination, as the pipeline sees it.
///
/// Generic over the transport so the same adapter runs against the live PDS
/// (`AtriumTransport<ReqwestAdapter>`) and against the scripted fake
/// (`AtriumTransport<RecordingAdapter>` or `FakeTransport`) with no code path
/// difference — which is what makes the behaviour proof meaningful.
pub struct BlueskyPublisher<T: BlueskyTransport> {
    provider: BlueskyProvider<T>,
}

impl<T: BlueskyTransport + Clone> Clone for BlueskyPublisher<T> {
    fn clone(&self) -> Self {
        Self {
            provider: self.provider.clone(),
        }
    }
}

impl<T: BlueskyTransport> BlueskyPublisher<T> {
    /// Wrap a provider.
    #[must_use]
    pub fn new(provider: BlueskyProvider<T>) -> Self {
        Self { provider }
    }

    /// Build one from a transport and credentials.
    #[must_use]
    pub fn with_transport(transport: T, credentials: BlueskyCredentials) -> Self {
        Self::new(BlueskyProvider::new(transport, credentials))
    }

    /// The provider underneath, for a caller that wants the readback/delete half
    /// directly (the delete round trip is proven through it).
    #[must_use]
    pub fn provider(&self) -> &BlueskyProvider<T> {
        &self.provider
    }

    /// The provider's transport, for a test that wants to inspect what was
    /// asked of the PDS (the seam tests count `putRecord` calls).
    #[must_use]
    pub fn transport(&self) -> &T {
        self.provider.transport()
    }

    /// The AT-URI a delivery identity would occupy.
    ///
    /// A function of the key alone, which is why reconcile needs no memory.
    #[must_use]
    pub fn candidate_uri(key: &DeliveryKey) -> String {
        let (platform, content_hash) = split_key(key);
        let rkey = delivery_rkey(platform, content_hash);
        // The repo segment is filled in by the PDS at write time; the candidate
        // the provider reports carries the session's DID. For the reconcile
        // query the repo is the session's own DID, so the rkey is the part that
        // has to be right here.
        format!("at://{}/{}/{}", "<repo>", "app.bsky.feed.post", rkey)
    }
}

/// Known-id readback + delete wiring (M1.3 chunk C7).
///
/// The pipeline trait has no delete method yet (surface wiring is chunk
/// C10), so these inherent methods expose the provider-level operations
/// on the adapter, mirroring the X (C4) and Instagram (C6) wiring.
/// Bluesky is native async, so — unlike X — there is no `spawn_blocking`
/// boundary: the calls are awaited directly.
impl<T: BlueskyTransport> BlueskyPublisher<T> {
    /// Map a `publish_images` outcome onto the pipeline vocabulary,
    /// with the same shapes the text path reports (`H-10` wiring).
    fn map_image_outcome(&self, outcome: PublishOutcome, image_count: usize) -> ProviderOutcome {
        match outcome {
            PublishOutcome::Published(post) => {
                let handle = post
                    .url
                    .as_deref()
                    .and_then(|url| url.strip_prefix("https://bsky.app/profile/"))
                    .and_then(|rest| rest.split('/').next())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.provider.credentials().identifier.clone());
                let rkey = post.uri.rsplit('/').next().unwrap_or_default().to_owned();
                let mut metadata = serde_json::Map::new();
                metadata.insert("cid".to_owned(), serde_json::json!(post.cid));
                metadata.insert("content_type".to_owned(), serde_json::json!("image"));
                metadata.insert("handle".to_owned(), serde_json::json!(handle.clone()));
                metadata.insert("images".to_owned(), serde_json::json!(image_count));
                metadata.insert("rkey".to_owned(), serde_json::json!(rkey));
                ProviderOutcome::Published {
                    post_id: post.uri,
                    url: post.url,
                    cid: Some(post.cid),
                    handle: Some(handle),
                    metadata,
                }
            }
            PublishOutcome::Refused(refusal) => ProviderOutcome::Refused {
                code: format!("BLUESKY_{}", refusal.code.as_str().to_uppercase()),
                detail: refusal.message,
            },
            PublishOutcome::NeedsReauth { detail } => ProviderOutcome::Failed {
                class: FailureClass::Permanent,
                code: "BLUESKY_NEEDS_REAUTH".to_owned(),
                detail: xpst_core::errors::truncate_error(&detail),
                metadata: serde_json::json!({"code": "rejected"}),
                declared_retryable: true,
            },
            PublishOutcome::Unconfirmed(unconfirmed) => {
                ProviderOutcome::unknown(xpst_core::errors::truncate_error(&unconfirmed.detail))
            }
            PublishOutcome::Failed {
                code,
                retryable,
                detail,
                retry_after_ms,
            } => {
                let detail = xpst_core::errors::truncate_error(&detail);
                if code == FailureCode::RateLimited {
                    let mut metadata = serde_json::Map::new();
                    metadata.insert("code".to_owned(), serde_json::json!("rate_limited"));
                    metadata.insert(
                        "retry_after_s".to_owned(),
                        serde_json::json!(retry_after_ms.map(|ms| ms / 1000)),
                    );
                    metadata.insert("status".to_owned(), serde_json::json!(429));
                    ProviderOutcome::RateLimited {
                        retry_after_ms,
                        detail,
                        metadata,
                    }
                } else {
                    ProviderOutcome::Failed {
                        class: if retryable {
                            FailureClass::Retryable
                        } else {
                            FailureClass::Permanent
                        },
                        code: format!("BLUESKY_{}", code.as_str().to_uppercase()),
                        detail,
                        metadata: serde_json::json!({
                            "code": code.as_str(),
                            "retry_after_s": retry_after_ms.map(|ms| ms / 1000),
                        }),
                        declared_retryable: true,
                    }
                }
            }
        }
    }

    /// Read back one known AT-URI in full: the provider's [`Readback`]
    /// verbatim, carrying the record's `cid`, the session `handle` and
    /// the `rkey` (`H-03`) alongside the tri-state answer.
    pub async fn readback_known_id_full(&self, post_id: &str) -> Readback {
        self.provider.readback(post_id).await
    }

    /// Read back one known AT-URI: Verified / NotFound / unconfirmed,
    /// mapped verbatim onto the pipeline's reconcile outcome. The
    /// `Found` url is built from the readback's own `handle`/`rkey`.
    /// An unanswerable readback stays `Unknown` — never `Absent`,
    /// which would invite a duplicate repost.
    pub async fn readback_known_id(&self, post_id: &str) -> ReconcileOutcome {
        let readback = self.provider.readback(post_id).await;
        match readback.state {
            ReadbackState::Verified => ReconcileOutcome::Found {
                post_id: readback.post_uri.clone(),
                url: match (&readback.handle, &readback.rkey) {
                    (Some(handle), Some(rkey)) => {
                        Some(format!("https://bsky.app/profile/{handle}/post/{rkey}"))
                    }
                    _ => None,
                },
            },
            ReadbackState::NotFound => ReconcileOutcome::Absent,
            ReadbackState::SubmittedUnconfirmed => ReconcileOutcome::unknown(
                readback
                    .detail
                    .unwrap_or_else(|| "the readback could not answer".to_owned()),
            ),
        }
    }

    /// Delete one known AT-URI. The provider report is returned
    /// verbatim: `Deleted` (including a PDS 404 / already-absent),
    /// `Refused` for a non-post collection (the `H-15` guard, decided
    /// before any network call), or `Pending` — never a fabricated
    /// success.
    pub async fn delete_known_id(&self, post_id: &str) -> DeleteReport {
        self.provider.delete(post_id).await
    }
}

/// `platform:content_hash` → its two halves.
///
/// [`DeliveryKey::as_str`] is the only accessor, and the separator is the first
/// `:` because a content hash never contains one.
fn split_key(key: &DeliveryKey) -> (&str, &str) {
    key.as_str()
        .split_once(':')
        .unwrap_or((PLATFORM, key.as_str()))
}

/// The record key for one intent, derived from its delivery identity.
fn intent_rkey(intent: &DestinationIntent) -> String {
    let (platform, content_hash) = split_key(&intent.key);
    delivery_rkey(platform, content_hash)
}

#[async_trait]
impl<T: BlueskyTransport + 'static> DestinationPublisher for BlueskyPublisher<T> {
    fn platform(&self) -> &str {
        PLATFORM
    }

    async fn publish(&self, intent: &DestinationIntent) -> ProviderOutcome {
        // Image and carousel intents go to `publish_images` (`H-10`):
        // refusing them with the video sentence was the defect §4.3.1
        // names. The media bytes are read here, at the adapter seam
        // that owns the filesystem; the provider checks every limit
        // before the first upload.
        if matches!(
            intent.content_type,
            xpst_core::content::ContentType::Image | xpst_core::content::ContentType::Carousel
        ) {
            let mut inputs = Vec::with_capacity(intent.media.len());
            for media in &intent.media {
                let filename = media
                    .path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&media.path)
                    .to_owned();
                match tokio::fs::read(&media.path).await {
                    Ok(bytes) => inputs.push(ImageInput::new(filename, bytes)),
                    Err(error) => {
                        return ProviderOutcome::Failed {
                            class: FailureClass::Permanent,
                            code: "BLUESKY_MEDIA_READ_FAILED".to_owned(),
                            detail: format!("could not read image {}: {error}", media.path),
                            metadata: serde_json::json!({"code": "media_read_failed"}),
                            declared_retryable: true,
                        };
                    }
                }
            }
            let outcome = self.provider.publish_images(&inputs, &intent.caption).await;
            return self.map_image_outcome(outcome, inputs.len());
        }
        // A video is not a record this adapter writes. Refusing here (rather than
        // letting the route planner be the only guard) is the uploader-side
        // second check design §2.4 asks for: a caller that bypassed the plan
        // still cannot publish a video as a text post.
        if intent.content_type != xpst_core::content::ContentType::Text {
            return ProviderOutcome::Refused {
                code: "BLUESKY_VIDEO_NEEDS_VIDEO_SERVICE".to_owned(),
                detail: format!(
                    "bluesky publishes text and image posts; a {} post has to go through \
                     Bluesky's video service, which this adapter does not drive",
                    intent.content_type.as_str()
                ),
            };
        }
        let rkey = intent_rkey(intent);
        match self
            .provider
            .publish_text_with_rkey(&intent.caption, &rkey)
            .await
        {
            PublishOutcome::Published(post) => {
                // The shipped `UploadResult.metadata` for a Bluesky publish is
                // `{cid, content_type, handle, images, rkey}` — the fields the
                // uploader reported — and the MCP document serves it verbatim.
                // `rkey` is the record key an agent needs to delete the post.
                // `L-02`: the receipt handle is the SESSION's handle
                // (the provider built the permalink from it), not the
                // configured identifier, which may be a DID.
                let handle = post
                    .url
                    .as_deref()
                    .and_then(|url| url.strip_prefix("https://bsky.app/profile/"))
                    .and_then(|rest| rest.split('/').next())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.provider.credentials().identifier.clone());
                let rkey = post.uri.rsplit('/').next().unwrap_or_default().to_owned();
                let mut metadata = serde_json::Map::new();
                metadata.insert("cid".to_owned(), serde_json::json!(post.cid));
                metadata.insert("content_type".to_owned(), serde_json::json!("text"));
                metadata.insert("handle".to_owned(), serde_json::json!(handle));
                metadata.insert("images".to_owned(), serde_json::json!(0));
                metadata.insert("rkey".to_owned(), serde_json::json!(rkey));
                ProviderOutcome::Published {
                    post_id: post.uri,
                    url: post.url,
                    cid: Some(post.cid),
                    handle: Some(handle),
                    metadata,
                }
            }
            PublishOutcome::Refused(refusal) => ProviderOutcome::Refused {
                code: format!("BLUESKY_{}", refusal.code.as_str().to_uppercase()),
                detail: refusal.message,
            },
            PublishOutcome::NeedsReauth { detail } => ProviderOutcome::Failed {
                class: FailureClass::Permanent,
                code: "BLUESKY_NEEDS_REAUTH".to_owned(),
                detail: xpst_core::errors::truncate_error(&detail),
                // The shipped `UploadResult` for a 401 carries the uploader's
                // `rejected` code, which the MCP document serves verbatim.
                metadata: serde_json::json!({"code": "rejected"}),
                // The shipped `BLUESKY_SESSION_ERROR` result declares
                // `retryable=False`, so the row carries both keys.
                declared_retryable: true,
            },
            PublishOutcome::Unconfirmed(unconfirmed) => {
                ProviderOutcome::unknown(xpst_core::errors::truncate_error(&unconfirmed.detail))
            }
            PublishOutcome::Failed {
                code,
                retryable,
                detail,
                retry_after_ms,
            } => {
                let detail = xpst_core::errors::truncate_error(&detail);
                if code == FailureCode::RateLimited {
                    // The shipped `_http_failure` builds the uploader's own
                    // metadata for a 429 — `{code: rate_limited, retry_after_s,
                    // status: 429}` — and the MCP document serves it verbatim.
                    // `retry_after_s` is the provider's own number (null when it
                    // sent no `Retry-After`), never a derived wait.
                    let mut metadata = serde_json::Map::new();
                    metadata.insert("code".to_owned(), serde_json::json!("rate_limited"));
                    metadata.insert(
                        "retry_after_s".to_owned(),
                        serde_json::json!(retry_after_ms.map(|ms| ms / 1000)),
                    );
                    metadata.insert("status".to_owned(), serde_json::json!(429));
                    ProviderOutcome::RateLimited {
                        retry_after_ms,
                        detail,
                        metadata,
                    }
                } else {
                    ProviderOutcome::Failed {
                        class: if retryable {
                            FailureClass::Retryable
                        } else {
                            FailureClass::Permanent
                        },
                        code: format!("BLUESKY_{}", code.as_str().to_uppercase()),
                        detail,
                        // The uploader's own machine code, which the MCP document
                        // serves verbatim under `results.<p>.metadata`.
                        metadata: serde_json::json!({
                            "code": code.as_str(),
                            "retry_after_s": retry_after_ms.map(|ms| ms / 1000),
                        }),
                        // The shipped `_http_failure` sets `retryable` from the
                        // provider's own class, so the row carries both keys.
                        declared_retryable: true,
                    }
                }
            }
        }
    }

    /// Ask the PDS whether the record this delivery identity names exists.
    ///
    /// The candidate is recomputed from the key, so this works in a process that
    /// never saw the original attempt. Three answers, and the mapping is the
    /// safety property:
    ///
    /// * the PDS returned the record → `Found` (the ambiguous attempt landed);
    /// * the PDS answered `RecordNotFound` → `Absent` (a retry cannot double-post);
    /// * anything else — including "the PDS was not asked" — → `Unknown`, which
    ///   keeps the destination blocked rather than retried blind.
    async fn reconcile(&self, key: &DeliveryKey) -> ReconcileOutcome {
        let (platform, content_hash) = split_key(key);
        let rkey = delivery_rkey(platform, content_hash);
        // The repo is the session's own DID, which only the provider knows. Ask
        // it for the session first, then build the exact URI.
        let session = match self.provider.authenticate().await {
            Ok(session) => session,
            Err(failure) => {
                return ReconcileOutcome::unknown(format!(
                    "the PDS was not asked, so the attempt stays unconfirmed: {}",
                    failure.detail()
                ))
            }
        };
        let uri = format!(
            "at://{}/{}/{}",
            session.did,
            xpst_provider_bluesky::capabilities::POST_COLLECTION,
            rkey
        );
        let readback = self.provider.readback(&uri).await;
        match readback.state {
            ReadbackState::Verified => ReconcileOutcome::Found {
                post_id: readback.post_uri.clone(),
                url: Some(format!(
                    "https://bsky.app/profile/{}/post/{}",
                    session.handle, rkey
                )),
            },
            ReadbackState::NotFound => ReconcileOutcome::Absent,
            ReadbackState::SubmittedUnconfirmed => ReconcileOutcome::unknown(
                readback
                    .detail
                    .unwrap_or_else(|| "the readback could not answer".to_owned()),
            ),
        }
    }
}

/// The [`SessionStore`] seam wired to the encrypted credential store
/// (§4.2 fix 3): the provider's persisted session lives under
/// `bluesky_session` in `xpst-auth::CredentialStore`, so a fresh
/// process reuses the previous process's login (refreshing it if the
/// PDS has expired it) instead of paying a `createSession` every run.
pub struct CredentialStoreSessionStore {
    store: std::sync::Arc<xpst_auth::credentials::CredentialStore>,
}

impl CredentialStoreSessionStore {
    /// A store rooted at `config_dir` (the `CredentialStore` root).
    #[must_use]
    pub fn new(config_dir: &std::path::Path) -> Self {
        Self {
            store: std::sync::Arc::new(xpst_auth::credentials::CredentialStore::new(config_dir)),
        }
    }
}

impl SessionStore for CredentialStoreSessionStore {
    fn load_session(&self) -> Option<String> {
        self.store.retrieve(BLUESKY_SESSION_KEY)
    }

    fn save_session(&self, serialized: &str) {
        // A failed save degrades to the pre-9b behaviour (one
        // createSession next run); it must never fail a publish.
        let _ = self.store.store(BLUESKY_SESSION_KEY, serialized);
    }

    fn clear_session(&self) {
        self.store.delete(BLUESKY_SESSION_KEY);
    }
}

/// The transport error a caller sees when a live publish cannot even start.
///
/// Kept here rather than in the provider crate because it is a *composition*
/// failure: the service origin or the credential is unusable, so no request is
/// attempted and nothing is published.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    #[error("bluesky: {0}")]
    Transport(String),
    #[error("bluesky: {0}")]
    Credential(String),
}

/// Build the live adapter for a configured account.
///
/// `service` is `accounts.bluesky.service` (a bare host is accepted); the
/// credentials are the handle plus the app password from the credential store.
/// Nothing here dials: `AtriumTransport::new` builds a client and the first
/// request happens on the first publish.
pub fn live_publisher(
    service: &str,
    identifier: &str,
    app_password: &str,
) -> Result<BlueskyPublisher<xpst_provider_bluesky::atrium::AtriumTransport>, AdapterError> {
    if identifier.trim().is_empty() {
        return Err(AdapterError::Credential(
            "accounts.bluesky.identifier is empty, so there is no account to publish as".to_owned(),
        ));
    }
    if app_password.trim().is_empty() {
        // The shipped uploader raises this sentence from `_create_session`, the
        // upload service turns it into a failed `UploadResult`, and the run
        // reports one failed row and exits 3. Reproduced verbatim so the live
        // document matches — a different sentence here would be a different
        // document for the same fact.
        return Err(AdapterError::Credential(
            "BLUESKY_NOT_CONFIGURED: no Bluesky handle/app password is stored. Run `xpst auth \
             bluesky` (Settings on the desktop app) to connect the account."
                .to_owned(),
        ));
    }
    let transport = xpst_provider_bluesky::atrium::AtriumTransport::new(service)
        .map_err(|error| AdapterError::Transport(error.to_string()))?;
    Ok(BlueskyPublisher::with_transport(
        transport,
        BlueskyCredentials::new(identifier, app_password),
    ))
}

/// [`live_publisher`] with the cross-process session store wired to
/// the credential store at `config_dir` (§4.2 fix 3).
pub fn live_publisher_persistent(
    service: &str,
    identifier: &str,
    app_password: &str,
    config_dir: &std::path::Path,
) -> Result<BlueskyPublisher<xpst_provider_bluesky::atrium::AtriumTransport>, AdapterError> {
    let publisher = live_publisher(service, identifier, app_password)?;
    let store: std::sync::Arc<dyn SessionStore> =
        std::sync::Arc::new(CredentialStoreSessionStore::new(config_dir));
    Ok(BlueskyPublisher::new(
        publisher.provider.clone_with_session_store(store),
    ))
}

/// The AT-URI a delivery identity occupies once the repo is known.
///
/// Exposed for a caller that has a session (the delete round trip) and wants the
/// same derivation the adapter uses.
#[must_use]
pub fn at_uri_for(repo: &str, key: &DeliveryKey) -> String {
    let (platform, content_hash) = split_key(key);
    let rkey = delivery_rkey(platform, content_hash);
    AtUri {
        repo: repo.to_owned(),
        collection: xpst_provider_bluesky::capabilities::POST_COLLECTION.to_owned(),
        rkey,
    }
    .to_uri()
}

/// Whether a transport error means "the request may have been written".
///
/// Re-exported so a caller classifying its own transport failure uses the same
/// rule the adapter does.
#[must_use]
pub fn may_have_been_written(error: &TransportError) -> bool {
    error.may_have_been_written()
}

#[cfg(test)]
mod tests {
    use super::*;
    use xpst_core::content::ContentType;
    use xpst_pipeline::intent::MediaRef;
    use xpst_provider_bluesky::fake::FakeTransport;

    fn intent(caption: &str) -> DestinationIntent {
        DestinationIntent {
            platform: PLATFORM.to_owned(),
            content_type: ContentType::Text,
            mode: None,
            caption: caption.to_owned(),
            media: Vec::<MediaRef>::new(),
            key: DeliveryKey::new(PLATFORM, "content-hash-0001"),
            visibility: None,
        }
    }

    fn publisher(fake: FakeTransport) -> BlueskyPublisher<FakeTransport> {
        BlueskyPublisher::with_transport(fake, BlueskyCredentials::new("handle.test", "pw"))
    }

    #[tokio::test]
    async fn a_text_post_publishes_under_the_content_derived_key() {
        let fake = FakeTransport::new();
        let publisher = publisher(fake);
        let outcome = publisher.publish(&intent("hello")).await;
        let ProviderOutcome::Published { post_id, url, .. } = outcome else {
            panic!("expected a publish, got {outcome:?}");
        };
        let expected_rkey = delivery_rkey(PLATFORM, "content-hash-0001");
        assert!(post_id.ends_with(&expected_rkey), "{post_id}");
        assert!(url.is_some_and(|url| url.contains(&expected_rkey)));
        assert_eq!(publisher.provider().transport().record_count(), 1);
    }

    #[tokio::test]
    async fn a_video_intent_is_refused_without_a_network_call() {
        let fake = FakeTransport::new();
        let publisher = publisher(fake);
        let mut video = intent("clip");
        video.content_type = ContentType::Video;
        let outcome = publisher.publish(&video).await;
        let ProviderOutcome::Refused { code, .. } = outcome else {
            panic!("expected a refusal, got {outcome:?}");
        };
        assert_eq!(code, "BLUESKY_VIDEO_NEEDS_VIDEO_SERVICE");
        assert_eq!(
            publisher.provider().transport().call_count(),
            0,
            "a refusal must not reach the PDS"
        );
    }

    #[tokio::test]
    async fn a_lost_answer_is_unknown_and_reconcile_finds_the_record() {
        let fake = FakeTransport::new();
        fake.lose_create_response(TransportError::Network {
            detail: "connection reset after the request was written".to_owned(),
        });
        let publisher = publisher(fake);
        let outcome = publisher.publish(&intent("hello")).await;
        assert!(
            matches!(outcome, ProviderOutcome::Unknown { .. }),
            "a lost answer is not a failure: {outcome:?}"
        );
        // The record landed; reconcile must find it by the content-derived key.
        let key = DeliveryKey::new(PLATFORM, "content-hash-0001");
        let reconciled = publisher.reconcile(&key).await;
        let ReconcileOutcome::Found { post_id, .. } = reconciled else {
            panic!("expected the record to be found, got {reconciled:?}");
        };
        assert!(post_id.ends_with(&delivery_rkey(PLATFORM, "content-hash-0001")));
        assert_eq!(publisher.provider().transport().record_count(), 1);
    }

    #[tokio::test]
    async fn a_throttled_pds_is_rate_limited_with_its_retry_after() {
        let fake = FakeTransport::new();
        fake.fail_create(TransportError::RateLimited {
            retry_after_s: Some(30),
            detail: "RateLimitExceeded".to_owned(),
        });
        let publisher = publisher(fake);
        let outcome = publisher.publish(&intent("hello")).await;
        let ProviderOutcome::RateLimited {
            retry_after_ms,
            detail,
            metadata,
        } = outcome
        else {
            panic!("expected a rate limit, got {outcome:?}");
        };
        assert_eq!(retry_after_ms, Some(30_000));
        assert!(detail.contains("RateLimitExceeded"), "{detail}");
        // The uploader's own metadata, which the MCP document serves verbatim.
        assert_eq!(metadata["code"], serde_json::json!("rate_limited"));
        assert_eq!(metadata["retry_after_s"], serde_json::json!(30));
        assert_eq!(metadata["status"], serde_json::json!(429));
    }

    #[tokio::test]
    async fn a_rejected_record_is_a_permanent_failure() {
        let fake = FakeTransport::new();
        fake.fail_create(TransportError::Rejected {
            status: 400,
            detail: "InvalidRequest".to_owned(),
        });
        let publisher = publisher(fake);
        let outcome = publisher.publish(&intent("hello")).await;
        let ProviderOutcome::Failed { class, .. } = outcome else {
            panic!("expected a failure, got {outcome:?}");
        };
        assert_eq!(class, FailureClass::Permanent);
    }

    #[tokio::test]
    async fn reconcile_answers_absent_when_the_record_is_not_there() {
        let fake = FakeTransport::new();
        let publisher = publisher(fake);
        let key = DeliveryKey::new(PLATFORM, "content-hash-0001");
        assert_eq!(publisher.reconcile(&key).await, ReconcileOutcome::Absent);
    }

    #[tokio::test]
    async fn reconcile_answers_unknown_when_the_pds_cannot_be_asked() {
        let fake = FakeTransport::new();
        fake.fail_get(TransportError::Upstream {
            status: 503,
            detail: "ServiceUnavailable".to_owned(),
        });
        let publisher = publisher(fake);
        let key = DeliveryKey::new(PLATFORM, "content-hash-0001");
        let reconciled = publisher.reconcile(&key).await;
        assert!(
            matches!(reconciled, ReconcileOutcome::Unknown { .. }),
            "an unanswerable readback must stay blocked: {reconciled:?}"
        );
    }

    #[test]
    fn the_candidate_uri_is_a_function_of_the_key_alone() {
        let key = DeliveryKey::new(PLATFORM, "content-hash-0001");
        let first = BlueskyPublisher::<FakeTransport>::candidate_uri(&key);
        let second = BlueskyPublisher::<FakeTransport>::candidate_uri(&key);
        assert_eq!(first, second);
        assert!(first.contains(&delivery_rkey(PLATFORM, "content-hash-0001")));
    }
}
