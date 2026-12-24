//! The publish boundary.
//!
//! One method — [`XPublisher::publish`] — owns the order of every check and
//! every byte that leaves the process:
//!
//! 1. credentials present (else `needs_reauth`, no request sent);
//! 2. text empty / over length, refused with the measured count;
//! 3. a media post must carry an asset key, so the cross-account rule can run;
//! 4. the media combination must be one X accepts (1–4 images, or 1 GIF, or 1
//!    video);
//! 5. cross-account duplicate refused against the ledger, under the documented
//!    policy;
//! 6. cost cap, if the caller set one — refused, never truncated;
//! 7. media upload (`initialize` → `append`×n → `finalize` → `STATUS`×n) for
//!    media posts, stopping only on an explicit `succeeded` from X;
//! 8. `POST /2/tweets`, OAuth 1.0a signed;
//! 9. only then is the asset recorded, so a failed post never blocks the retry
//!    and a successful one always blocks the second account.
//!
//! Steps 1–6 make no network call, which is why a refusal here costs nothing.
//! Steps 7–8 are the only places money is spent.
//!
//! # X API v2 media upload (Ruling 3)
//!
//! The v1.1 `upload.twitter.com/1.1/media/upload.json` endpoint was sunset, so
//! every media call now targets `https://api.x.com/2`:
//!
//! | Step | Method & path | Body | Success |
//! |---|---|---|---|
//! | initialize | `POST /2/media/upload/initialize` | JSON (`media_type`, `total_bytes`, `media_category`) | 200/202, `data.id` |
//! | append | `POST /2/media/upload/{id}/append` | multipart (`segment_index`, `media`) | **204**, no body |
//! | finalize | `POST /2/media/upload/{id}/finalize` | empty | 200/201, `data.id`, maybe `data.processing_info` |
//! | status | `GET /2/media/upload?command=STATUS&media_id={id}` | empty | 200, `data.processing_info` |
//! | create | `POST /2/tweets` | JSON (`text`?, `media.media_ids`) | 200/201, `data.id` |
//!
//! Signing stays canonical OAuth 1.0a User Context. JSON and multipart bodies
//! are **not** in the signature base (RFC 5849 §3.4.1.3); the `STATUS` query
//! string **is**, and the signer reads it from the URL.
//!
//! # Success is not one shape
//!
//! X's endpoints do not agree on what a successful response looks like, and this
//! module refuses to pretend otherwise. Each call site states the shape it
//! expects ([`SuccessShape`]). Requiring a JSON document from `append` is not a
//! harmless strictness: the live endpoint answers 204, so every append fails and
//! no media post can ever be published. The inverse mistake — swallowing parse
//! errors everywhere — would turn a truncated or proxied response into a silent
//! success on the endpoints whose bodies carry the media id. Both directions are
//! tested.
//!
//! # Only `succeeded` is ready — except when X says nothing at all
//!
//! `finalize` may answer while the media is still being processed
//! (`processing_info.state` of `pending` or `in_progress`, with
//! `check_after_secs`). Posting then references media that may not exist yet.
//!
//! But X **omits** `processing_info` entirely for a synchronous asset — a still
//! image, or a video it processed inline. Treating that absence as "not ready"
//! made every image upload spend twenty `STATUS` polls before posting (`C-10`).
//! So the two readers are different:
//!
//! * [`ProcessingState::from_finalize`] — absent means **`Ready`**;
//! * [`ProcessingState::from_status`] — absent means **`Waiting`**, because a
//!   `STATUS` answer that says nothing is not a success.
//!
//! # `POST /2/tweets` is the one call that can duplicate
//!
//! X mints the tweet id and has no client idempotency key, so a lost answer
//! cannot be retried blind. A pre-send transport failure is a plain
//! [`XError::Transport`]; a timeout, a post-send I/O failure, a 502/503/504 or a
//! truncated 2xx is [`XError::Unconfirmed`], carrying the uploaded media ids so
//! the operator can find the attempt.

use std::fmt;
use std::time::Duration;

use serde_json::{json, Value};

use crate::cost::{Cost, CostCap};
use crate::duplicate::{DuplicatePolicy, PublicationLedger, PublishedEntry};
use crate::error::{from_response, XError};
use crate::media::{Media, MediaCategory, MediaReader, MEDIA_CHUNK_BYTES};
use crate::preflight::{self, PreflightReport};
use crate::request::PublishRequest;
use crate::transport::{Body, Method, Multipart, Request, Response, Transport, TransportError};
use xpst_provider::oauth1::{fresh_nonce, percent_encode, Credentials, OAuth1Signer};

/// How many `STATUS` polls one upload may spend waiting for media to process.
///
/// A bound exists so a media job that never finishes cannot pin a publishing
/// queue indefinitely: after this many polls the upload is reported as
/// unconfirmed and nothing is posted. Twenty polls at X's own `check_after_secs`
/// covers the documented ceiling for video processing.
pub const MAX_PROCESSING_POLLS: usize = 20;

/// Poll interval used when `finalize`/`STATUS` does not say how long to wait.
const DEFAULT_PROCESSING_POLL_SECONDS: u64 = 1;

/// The shortest wait a `check_after_secs` may produce (`H-05`).
///
/// X has answered `0`, which turns the poll loop into a busy-wait against the
/// rate limit.
pub const MIN_POLL_WAIT_SECS: u64 = 1;

/// The longest wait a `check_after_secs` may produce (`H-05`).
///
/// X has answered values in the thousands; honouring one parks the publish for
/// hours inside a bounded loop that was supposed to finish in minutes.
pub const MAX_POLL_WAIT_SECS: u64 = 60;

/// How many times one `append` segment may be retried (`H-05`).
///
/// `append` with a fixed `segment_index` is idempotent, so a retry cannot
/// duplicate anything — unlike `POST /2/tweets`, which is never retried.
pub const MAX_SEGMENT_RETRIES: u32 = 3;

/// Base URLs, kept as data so tests point at a fake host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// The single v2 API root, e.g. `https://api.x.com/2`.
    ///
    /// One root for both media and tweets: v1.1's separate
    /// `upload.twitter.com/1.1` host was sunset, and keeping a second field
    /// would let a caller point half the protocol at a dead host.
    pub api: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            api: "https://api.x.com/2".to_string(),
        }
    }
}

impl Endpoints {
    #[must_use]
    pub fn new(api: impl Into<String>) -> Self {
        Self { api: api.into() }
    }

    fn base(&self) -> &str {
        self.api.trim_end_matches('/')
    }

    fn tweets(&self) -> String {
        format!("{}/tweets", self.base())
    }

    /// The known-id readback/delete URL (M1.3 chunk C4).
    pub(crate) fn tweet_by_id(&self, id: &str) -> String {
        format!("{}/tweets/{}", self.base(), percent_encode(id))
    }

    fn media_initialize(&self) -> String {
        format!("{}/media/upload/initialize", self.base())
    }

    fn media_append(&self, media_id: &str) -> String {
        format!(
            "{}/media/upload/{}/append",
            self.base(),
            percent_encode(media_id)
        )
    }

    fn media_finalize(&self, media_id: &str) -> String {
        format!(
            "{}/media/upload/{}/finalize",
            self.base(),
            percent_encode(media_id)
        )
    }

    fn media_status(&self, media_id: &str) -> String {
        format!(
            "{}/media/upload?command=STATUS&media_id={}",
            self.base(),
            percent_encode(media_id)
        )
    }
}

/// Time, as the boundary needs it (rate-limit text, duplicate window, OAuth
/// signatures).
///
/// Injected so the duplicate-window tests are deterministic instead of racing
/// midnight — and so the OAuth timestamp is the injected clock's, not a free
/// function's (`H-05`): a test that pins the clock must pin the signature too.
pub trait Clock {
    fn now_unix(&self) -> i64;
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> i64 {
        xpst_provider::oauth1::unix_timestamp()
    }
}

/// Pauses between media-processing polls and between `append` retries.
///
/// Injected for the same reason [`Clock`] is: a test that really waits the
/// documented processing interval is a test nobody runs, and a fake that cannot
/// pause cannot show that the client waited instead of posting immediately.
pub trait Wait {
    fn pause(&mut self, seconds: u64);
}

/// The real pause.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemWait;

impl Wait for SystemWait {
    fn pause(&mut self, seconds: u64) {
        if seconds > 0 {
            std::thread::sleep(Duration::from_secs(seconds));
        }
    }
}

/// What a successful response from a given endpoint is expected to carry.
///
/// This is per call site, not a general parser setting: it is the only way to
/// accept X's 204 from `append` without also accepting a truncated body from
/// `initialize`, `finalize`, `STATUS` or `POST /2/tweets`.
///
/// `append` is the one endpoint whose success is a *status* rather than a
/// document, and it is handled by [`XPublisher::append_segment`] directly — a
/// generic `expect_success` that demanded a parseable body would fail every
/// append, which is the defect this crate has shipped once already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuccessShape {
    /// Success carries a JSON document this crate reads. An empty or
    /// unparseable body is a failure, because the field the caller needs (the
    /// media id, the post id) is only in that document.
    Json,
}

/// What was published, and what it cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub post_id: String,
    pub url: String,
    pub cost: Cost,
    /// The identity recorded in the ledger, if the post had media.
    pub asset_key: Option<String>,
    /// The media ids X minted, in upload order (`M-07`).
    ///
    /// The shipped document reports `media_id` for a media post; carrying the
    /// whole list means a multi-image post reports all of them rather than
    /// inventing a single one.
    pub media_ids: Vec<String>,
}

/// X publishing over an injected [`Transport`].
pub struct XPublisher<T: Transport> {
    transport: T,
    signer: OAuth1Signer,
    endpoints: Endpoints,
    cost_cap: Option<CostCap>,
    /// What this publisher has already spent, in micro-dollars (`H-09`).
    ///
    /// A cap that only prices the *current* post is not a cap: a batch of twenty
    /// link posts each passes a $0.20 ceiling and spends $4.00.
    spent_micros: u64,
    duplicate_policy: DuplicatePolicy,
    ledger: PublicationLedger,
    clock: Box<dyn Clock>,
    wait: Box<dyn Wait>,
}

impl<T: Transport> fmt::Debug for XPublisher<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XPublisher")
            .field("endpoints", &self.endpoints)
            .field("cost_cap", &self.cost_cap)
            .field("spent_micros", &self.spent_micros)
            .field("duplicate_policy", &self.duplicate_policy)
            .field("ledger_entries", &self.ledger.entries().len())
            .finish_non_exhaustive()
    }
}

impl<T: Transport> XPublisher<T> {
    #[must_use]
    pub fn new(transport: T, credentials: Credentials) -> Self {
        Self {
            transport,
            signer: OAuth1Signer::new(credentials),
            endpoints: Endpoints::default(),
            cost_cap: None,
            spent_micros: 0,
            duplicate_policy: DuplicatePolicy::documented(),
            ledger: PublicationLedger::new(),
            clock: Box::new(SystemClock),
            wait: Box::new(SystemWait),
        }
    }

    #[must_use]
    pub fn with_endpoints(mut self, endpoints: Endpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// Set a spend ceiling. Without one, expensive posts are reported but never
    /// refused on cost.
    #[must_use]
    pub fn with_cost_cap(mut self, cap: CostCap) -> Self {
        self.cost_cap = Some(cap);
        self
    }

    /// Start from a spend a previous run already made, so a durable batch keeps
    /// its ceiling across processes.
    #[must_use]
    pub fn with_initial_spend(mut self, micros: u64) -> Self {
        self.spent_micros = micros;
        self
    }

    /// What this publisher has spent so far.
    #[must_use]
    pub const fn spent_micros(&self) -> u64 {
        self.spent_micros
    }

    /// Weaken the documented duplicate rule deliberately (see
    /// [`DuplicatePolicy`]).
    #[must_use]
    pub fn with_duplicate_policy(mut self, policy: DuplicatePolicy) -> Self {
        self.duplicate_policy = policy;
        self
    }

    #[must_use]
    pub fn with_clock(mut self, clock: Box<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Replace the pause between media-processing polls, so tests can prove the
    /// client waits without actually waiting.
    #[must_use]
    pub fn with_wait(mut self, wait: Box<dyn Wait>) -> Self {
        self.wait = wait;
        self
    }

    /// Load prior publications so the cross-account rule survives a restart
    /// once `xpst-store` supplies them.
    #[must_use]
    pub fn with_ledger(mut self, ledger: PublicationLedger) -> Self {
        self.ledger = ledger;
        self
    }

    /// Consume the publisher and return its transport, so a caller (or a test)
    /// can inspect what was sent.
    #[must_use]
    pub fn into_transport(self) -> T {
        self.transport
    }

    #[must_use]
    pub fn ledger(&self) -> &PublicationLedger {
        &self.ledger
    }

    /// Price a batch without sending anything.
    #[must_use]
    pub fn preflight(&self, requests: &[PublishRequest]) -> PreflightReport {
        let now = self.clock.now_unix();
        let policy = self.duplicate_policy;
        preflight::report(requests, self.cost_cap, |request| {
            request
                .asset_key
                .as_deref()
                .and_then(|key| self.ledger.conflict(key, &request.account, now, policy))
        })
    }

    /// Publish one post, or explain exactly why not.
    pub fn publish(&mut self, request: &PublishRequest) -> Result<Published, XError> {
        self.check_credentials()?;

        let cost = request.cost();
        self.check_text(request)?;
        let asset_key = self.checked_asset_key(request)?;
        if let Some(violation) = request.media_violation() {
            return Err(violation);
        }
        self.check_duplicate(request, asset_key.as_deref())?;
        self.check_cost(cost)?;

        let mut media_ids = Vec::with_capacity(request.media.len());
        for media in &request.media {
            media_ids.push(self.upload_media(media)?);
        }
        let post_id = self.create_post(&request.text, &media_ids)?;

        // The charge is incurred by `POST /2/tweets`, so it is counted once the
        // post exists — and also when the answer was lost, because an
        // unconfirmed tweet may well have been billed.
        self.spent_micros = self.spent_micros.saturating_add(cost.micros);

        if let Some(key) = &asset_key {
            self.ledger.record(PublishedEntry::new(
                key.clone(),
                request.account.clone(),
                self.clock.now_unix(),
                Some(post_id.clone()),
            ));
        }

        Ok(Published {
            url: format!("https://x.com/i/status/{post_id}"),
            post_id,
            cost,
            asset_key,
            media_ids,
        })
    }

    /// Known-id readback (M1.3 chunk C4): OAuth 1.0a signed
    /// GET /2/tweets/{id}. 200 data.id matching -> Found; 404 /
    /// codes 144/34 / Not Found Error -> Absent; everything else
    /// (401/403/429/5xx, transport, malformed, mismatched id, invalid
    /// id, incomplete credentials) -> Unknown, never Absent.
    pub fn readback_tweet(&mut self, tweet_id: &str) -> crate::readback::Readback {
        use crate::readback::Readback;
        if !crate::readback::is_valid_tweet_id(tweet_id) {
            return Readback::Unknown {
                detail: format!("invalid tweet id: {tweet_id:?}"),
                retry_after_ms: None,
            };
        }
        if let Err(error) = self.check_credentials() {
            return Readback::Unknown {
                detail: error.to_string(),
                retry_after_ms: None,
            };
        }
        let request = Request::new(Method::Get, self.endpoints.tweet_by_id(tweet_id));
        match self.send(request, &[]) {
            Ok(response) => crate::readback::classify_readback_response(&response, tweet_id),
            Err(error) => Readback::Unknown {
                detail: format!("transport failed: {error}"),
                retry_after_ms: None,
            },
        }
    }

    /// Known-id delete (M1.3 chunk C4): OAuth 1.0a signed
    /// DELETE /2/tweets/{id}. 200 data.deleted == true ->
    /// Deleted { already_absent: false }; 404 / codes 144/34 /
    /// Not Found Error -> Deleted { already_absent: true }; everything
    /// else -> Pending, never Deleted.
    pub fn delete_tweet(&mut self, tweet_id: &str) -> crate::delete::DeleteOutcome {
        use crate::delete::DeleteOutcome;
        if !crate::readback::is_valid_tweet_id(tweet_id) {
            return DeleteOutcome::Pending {
                detail: format!("invalid tweet id: {tweet_id:?}"),
                retry_after_ms: None,
            };
        }
        if let Err(error) = self.check_credentials() {
            return DeleteOutcome::Pending {
                detail: error.to_string(),
                retry_after_ms: None,
            };
        }
        let request = Request::new(Method::Delete, self.endpoints.tweet_by_id(tweet_id));
        match self.send(request, &[]) {
            Ok(response) => crate::delete::classify_delete_response(&response),
            Err(error) => DeleteOutcome::Pending {
                detail: format!("transport failed: {error}"),
                retry_after_ms: None,
            },
        }
    }

    fn check_credentials(&self) -> Result<(), XError> {
        if self.signer.credentials().is_complete() {
            Ok(())
        } else {
            Err(XError::NeedsReauth {
                detail: "consumer key/secret and access token/secret are all required; \
                         complete the OAuth flow again"
                    .to_string(),
            })
        }
    }

    fn check_text(&self, request: &PublishRequest) -> Result<(), XError> {
        if request.media.is_empty() && request.text.trim().is_empty() {
            return Err(XError::TextEmpty);
        }
        if let Some(limit) = preflight::x_text_limit() {
            let measured = request.text_length();
            if measured > limit {
                return Err(XError::TextTooLong { measured, limit });
            }
        }
        Ok(())
    }

    fn checked_asset_key(&self, request: &PublishRequest) -> Result<Option<String>, XError> {
        match request.asset_key.as_deref().map(str::trim) {
            Some(key) if !key.is_empty() => Ok(Some(key.to_string())),
            _ if !request.media.is_empty() => Err(XError::AssetKeyRequired),
            _ => Ok(None),
        }
    }

    fn check_duplicate(
        &self,
        request: &PublishRequest,
        asset_key: Option<&str>,
    ) -> Result<(), XError> {
        let Some(key) = asset_key else {
            return Ok(());
        };
        let now = self.clock.now_unix();
        match self
            .ledger
            .conflict(key, &request.account, now, self.duplicate_policy)
        {
            Some(conflict) => Err(XError::DuplicateAcrossAccounts {
                asset_key: conflict.asset_key,
                other_account: conflict.other_account,
                posted_at: conflict.posted_at,
                window_seconds: conflict.window_seconds,
            }),
            None => Ok(()),
        }
    }

    /// Whether this post fits the remaining budget (`H-09`).
    ///
    /// The comparison is against `spent + this`, not against `this`: a cap that
    /// only prices one post lets a batch spend an unbounded multiple of it.
    fn check_cost(&self, cost: Cost) -> Result<(), XError> {
        match self.cost_cap {
            Some(cap) => {
                let planned = self.spent_micros.saturating_add(cost.micros);
                if planned > cap.max_micros {
                    Err(XError::CostCapExceeded {
                        planned_micros: planned,
                        cap_micros: cap.max_micros,
                    })
                } else {
                    Ok(())
                }
            }
            None => Ok(()),
        }
    }

    /// Upload one media item and return its id.
    fn upload_media(&mut self, media: &Media) -> Result<String, XError> {
        let category = media
            .category()
            .ok_or_else(|| XError::UnsupportedMediaType {
                media_type: media.media_type.clone(),
            })?;

        // The descriptor is opened once, before `initialize`, so the size the
        // upload is declared with is the size the segments are read from
        // (`H-11`).
        let mut reader = MediaReader::open(media)?;
        let total_bytes = reader.total_bytes();
        if total_bytes == 0 {
            return Err(XError::EmptyMedia);
        }
        if total_bytes > category.max_bytes() {
            return Err(XError::MediaTooLarge {
                measured: total_bytes,
                limit: category.max_bytes(),
                category: category.label(),
            });
        }

        // initialize: JSON with the category, which is what makes X process a
        // video as a video (`C-10`).
        let payload = json!({
            "media_type": media.media_type,
            "total_bytes": total_bytes,
            "media_category": category.as_str(),
        });
        let bytes = serde_json::to_vec(&payload).map_err(|error| XError::Transport {
            detail: format!("could not serialise the initialize body: {error}"),
        })?;
        let init = self
            .send(
                Request::new(Method::Post, self.endpoints.media_initialize())
                    .header("Content-Type", "application/json")
                    .body(Body::Json(bytes)),
                &[],
            )
            .map_err(|error| XError::Transport {
                detail: error.to_string(),
            })?;
        let media_id = media_id_from(&self.expect_json(init)?)?;

        // append: one segment at a time, retried on a retryable failure.
        let segments = reader.segment_count();
        for index in 0..segments {
            let segment = reader.read_segment(index)?;
            let multipart = Multipart {
                fields: vec![("segment_index".into(), index.to_string())],
                file_field: "media".into(),
                file_name: media.upload_name().into(),
                content_type: media.media_type.clone(),
                bytes: segment,
            };
            self.append_segment(&media_id, multipart)?;
        }

        // finalize: a JSON body that may or may not describe processing.
        let finalize = self
            .send(
                Request::new(Method::Post, self.endpoints.media_finalize(&media_id)),
                &[],
            )
            .map_err(|error| XError::Transport {
                detail: error.to_string(),
            })?;
        let finalize = self.expect_json(finalize)?;
        self.await_media_ready(&media_id, &finalize)?;
        Ok(media_id)
    }

    /// `POST /2/media/upload/{id}/append`, retried on a retryable failure.
    ///
    /// A fixed `segment_index` makes this idempotent, so a retry cannot duplicate
    /// anything — which is exactly why it is safe here and not on
    /// `POST /2/tweets`.
    fn append_segment(&mut self, media_id: &str, multipart: Multipart) -> Result<(), XError> {
        let mut attempt = 0u32;
        loop {
            let request = Request::new(Method::Post, self.endpoints.media_append(media_id))
                .header("Content-Type", "multipart/form-data")
                .body(Body::Multipart(multipart.clone()));
            match self.send(request, &[]) {
                Ok(response) => {
                    if response.is_success() {
                        // `append` answers 204 with no body; a 200 with a JSON
                        // body is also documented. Both are success.
                        return Ok(());
                    }
                    let error = from_response(&response);
                    if attempt >= MAX_SEGMENT_RETRIES || !is_retryable_status(response.status) {
                        return Err(error);
                    }
                    attempt += 1;
                    self.wait.pause(1u64 << attempt.min(5));
                }
                Err(error) => {
                    if attempt >= MAX_SEGMENT_RETRIES || !error.is_retryable() {
                        return Err(XError::Transport {
                            detail: error.to_string(),
                        });
                    }
                    attempt += 1;
                    self.wait.pause(1u64 << attempt.min(5));
                }
            }
        }
    }

    /// `POST /2/tweets`, OAuth 1.0a signed.
    ///
    /// The body omits `text` entirely when there is none (`H-10`): X rejects
    /// `{"text": "", "media": …}` with a validation error, so a media-only post
    /// must carry only `media`.
    fn create_post(&mut self, text: &str, media_ids: &[String]) -> Result<String, XError> {
        let mut payload = serde_json::Map::new();
        if !text.trim().is_empty() {
            payload.insert("text".to_string(), json!(text));
        }
        if !media_ids.is_empty() {
            payload.insert("media".to_string(), json!({ "media_ids": media_ids }));
        }
        let bytes =
            serde_json::to_vec(&Value::Object(payload)).map_err(|error| XError::Transport {
                detail: format!("could not serialise the post body: {error}"),
            })?;

        let request = Request::new(Method::Post, self.endpoints.tweets())
            .header("Content-Type", "application/json")
            .body(Body::Json(bytes));

        // The one call that can duplicate. A pre-send failure proves nothing was
        // delivered; anything else may have created the tweet.
        let response = match self.send(request, &[]) {
            Ok(response) => response,
            Err(error) if error.is_pre_send() => {
                return Err(XError::Transport {
                    detail: error.to_string(),
                })
            }
            Err(error) => {
                return Err(XError::Unconfirmed {
                    detail: error.to_string(),
                    media_ids: media_ids.to_vec(),
                })
            }
        };

        // A 5xx from the gateway may have committed the tweet.
        if matches!(response.status, 502..=504) {
            return Err(XError::Unconfirmed {
                detail: format!(
                    "POST /2/tweets answered HTTP {}; the tweet may have been created",
                    response.status
                ),
                media_ids: media_ids.to_vec(),
            });
        }
        if !response.is_success() {
            return Err(from_response(&response));
        }

        // A truncated or unparseable 2xx is unconfirmed too: the tweet may exist
        // and the body that names it was lost.
        let value: Value = match serde_json::from_slice(&response.body) {
            Ok(value) => value,
            Err(error) => {
                return Err(XError::Unconfirmed {
                    detail: format!(
                        "POST /2/tweets answered HTTP {} with an unreadable body ({error}); the \
                         tweet may have been created",
                        response.status
                    ),
                    media_ids: media_ids.to_vec(),
                })
            }
        };
        match value
            .get("data")
            .and_then(|data| data.get("id"))
            .and_then(Value::as_str)
        {
            Some(id) => Ok(id.to_string()),
            None => Err(XError::Unconfirmed {
                detail: format!(
                    "POST /2/tweets answered HTTP {} without a post id ({}); the tweet may have \
                     been created",
                    response.status,
                    truncate(&response.body_text(), 200)
                ),
                media_ids: media_ids.to_vec(),
            }),
        }
    }

    /// `GET /2/media/upload?command=STATUS&media_id=…`, signed like any other
    /// request (the query string is part of the OAuth signature base).
    fn media_status(&mut self, media_id: &str) -> Result<Value, XError> {
        let response = self
            .send(
                Request::new(Method::Get, self.endpoints.media_status(media_id)),
                &[],
            )
            .map_err(|error| XError::Transport {
                detail: error.to_string(),
            })?;
        self.expect_json(response)
    }

    /// Wait until X states the media is processed, or say it was not confirmed.
    ///
    /// `finalize`'s answer is read with [`ProcessingState::from_finalize`], where
    /// an absent `processing_info` means **ready** (`C-10`): X omits it for a
    /// synchronous asset, and treating that as "not ready" made every image
    /// upload spend twenty `STATUS` polls. A `STATUS` answer is read with
    /// [`ProcessingState::from_status`], where absent means "keep waiting".
    fn await_media_ready(&mut self, media_id: &str, finalize: &Value) -> Result<(), XError> {
        let mut state = ProcessingState::from_finalize(finalize);
        let mut polls = 0usize;
        loop {
            match state {
                ProcessingState::Ready => return Ok(()),
                ProcessingState::Failed { detail } => {
                    return Err(XError::Api {
                        status: 200,
                        code: None,
                        detail: format!("X rejected the media during processing: {detail}"),
                    })
                }
                ProcessingState::Waiting {
                    state: last_state,
                    check_after_seconds,
                } => {
                    if polls >= MAX_PROCESSING_POLLS {
                        return Err(XError::MediaProcessingUnconfirmed {
                            media_id: media_id.to_string(),
                            state: last_state,
                            polls,
                        });
                    }
                    let wait = check_after_seconds
                        .unwrap_or(DEFAULT_PROCESSING_POLL_SECONDS)
                        .clamp(MIN_POLL_WAIT_SECS, MAX_POLL_WAIT_SECS);
                    self.wait.pause(wait);
                    polls += 1;
                    let status = self.media_status(media_id)?;
                    state = ProcessingState::from_status(&status);
                }
            }
        }
    }

    /// Sign and send. Form fields are part of the OAuth signature base; JSON and
    /// multipart bodies are not (RFC 5849 §3.4.1.3).
    ///
    /// The timestamp comes from `self.clock`, not a free function (`H-05`): a
    /// caller that injects a clock to make the duplicate window deterministic
    /// must get the same clock in the signature, or a test that pins time
    /// produces a signature X would reject.
    fn send(
        &mut self,
        request: Request,
        signed_form: &[(String, String)],
    ) -> Result<Response, TransportError> {
        let authorization = self.signer.authorization_header(
            request.method.as_str(),
            &request.url,
            signed_form,
            &fresh_nonce(),
            self.clock.now_unix(),
        );
        let request = request.header("Authorization", authorization);
        self.transport.send(&request)
    }

    /// Success for an endpoint whose body carries data this crate reads.
    ///
    /// An empty body here is a failure, not a shrug: `initialize` is where the
    /// media id comes from, and a truncated or intercepted response must not be
    /// mistaken for one.
    fn expect_json(&self, response: Response) -> Result<Value, XError> {
        let status = response.status;
        self.expect_success(response, SuccessShape::Json)?
            .ok_or_else(|| XError::Api {
                status,
                code: None,
                detail: "this endpoint's contract is JSON, but no document was returned"
                    .to_string(),
            })
    }

    fn expect_success(
        &self,
        response: Response,
        shape: SuccessShape,
    ) -> Result<Option<Value>, XError> {
        if !response.is_success() {
            return Err(from_response(&response));
        }
        match shape {
            SuccessShape::Json if response.body_is_empty() => Err(XError::Api {
                status: response.status,
                code: None,
                detail: format!(
                    "HTTP {} with an empty body, but this endpoint's contract is JSON \
                     (nothing in it was read, so this is not treated as success)",
                    response.status
                ),
            }),
            SuccessShape::Json => {
                serde_json::from_slice(&response.body)
                    .map(Some)
                    .map_err(|error| XError::Api {
                        status: response.status,
                        code: None,
                        detail: format!(
                            "unreadable response body ({error}): {}",
                            response.body_text()
                        ),
                    })
            }
        }
    }
}

/// Whether a status is worth retrying an `append` segment for.
fn is_retryable_status(status: u16) -> bool {
    (500..600).contains(&status) || status == 429
}

/// What a `finalize` or `STATUS` body says about media processing.
///
/// X documents four states (`pending`, `in_progress`, `succeeded`, `failed`).
/// The two readers differ on what an *absent* `processing_info` means, and that
/// difference is the whole of `C-10`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProcessingState {
    /// `succeeded`, or absent on `finalize`: X says the media is usable.
    Ready,
    /// `failed`: X rejected the media; uploading more will not help.
    Failed { detail: String },
    /// Not known to be usable yet: `pending`, `in_progress`, an unrecognised
    /// state, or (on `STATUS`) no `processing_info` field.
    Waiting {
        state: String,
        check_after_seconds: Option<u64>,
    },
}

impl ProcessingState {
    /// Read a `finalize` answer.
    ///
    /// **Absent `processing_info` means `Ready`.** X omits the field for a
    /// synchronous asset — a still image, or a video it processed inline — and
    /// the previous reader treated that as "not ready", so every image upload
    /// spent twenty `STATUS` polls before posting.
    fn from_finalize(body: &Value) -> Self {
        let Some(info) = processing_info(body) else {
            return Self::Ready;
        };
        Self::read(info)
    }

    /// Read a `STATUS` answer.
    ///
    /// Absent `processing_info` here means **`Waiting`**, not ready: a `STATUS`
    /// answer that says nothing is not a success, and the bounded poll loop is
    /// what stops it.
    fn from_status(body: &Value) -> Self {
        let Some(info) = processing_info(body) else {
            return Self::Waiting {
                state: "absent".to_string(),
                check_after_seconds: None,
            };
        };
        Self::read(info)
    }

    fn read(info: &Value) -> Self {
        let state = info
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("absent");
        let check_after_seconds = info.get("check_after_secs").and_then(Value::as_u64);
        match state {
            "succeeded" => Self::Ready,
            "failed" => Self::Failed {
                detail: info.to_string(),
            },
            other => Self::Waiting {
                state: other.to_string(),
                check_after_seconds,
            },
        }
    }
}

/// The `processing_info` object of a v2 payload.
///
/// X API v2 nests it under `data`; v1.1 put it at the top level. Both are read,
/// because a proxy or a transitional endpoint may answer either.
fn processing_info(body: &Value) -> Option<&Value> {
    body.get("data")
        .and_then(|data| data.get("processing_info"))
        .or_else(|| body.get("processing_info"))
}

/// The media id of a v2 `initialize`/`finalize` answer.
///
/// v2 nests it under `data.id`; the v1.1 spellings (`media_id_string`,
/// `media_id`) are kept as fallbacks so a transitional endpoint still works.
fn media_id_from(value: &Value) -> Result<String, XError> {
    let object = value
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(value);
    if let Some(id) = object.get("id").and_then(Value::as_str) {
        return Ok(id.to_string());
    }
    if let Some(id) = object.get("media_id_string").and_then(Value::as_str) {
        return Ok(id.to_string());
    }
    if let Some(id) = object.get("media_id").and_then(Value::as_u64) {
        return Ok(id.to_string());
    }
    Err(XError::Api {
        status: 200,
        code: None,
        detail: format!("no media id in the response: {value}"),
    })
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}

/// The chunk size the client uses, exposed so a test can size a fixture.
#[must_use]
pub const fn chunk_bytes() -> usize {
    MEDIA_CHUNK_BYTES
}

/// The category a media item is uploaded as, exposed for a wire test.
#[must_use]
pub fn category_of(media: &Media) -> Option<MediaCategory> {
    media.category()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finalize_body(processing: Option<&str>) -> Value {
        match processing {
            Some(state) => json!({"data": {"id": "1", "processing_info": {"state": state}}}),
            None => json!({"data": {"id": "1"}}),
        }
    }

    /// `C-10`: absent `processing_info` on `finalize` is ready, not waiting.
    #[test]
    fn an_absent_processing_info_on_finalize_is_ready() {
        assert_eq!(
            ProcessingState::from_finalize(&finalize_body(None)),
            ProcessingState::Ready
        );
    }

    /// `C-10`: absent `processing_info` on `STATUS` is still waiting.
    #[test]
    fn an_absent_processing_info_on_status_is_waiting() {
        assert!(matches!(
            ProcessingState::from_status(&json!({"data": {"id": "1"}})),
            ProcessingState::Waiting { .. }
        ));
    }

    #[test]
    fn a_present_processing_info_is_read_the_same_way_by_both() {
        assert_eq!(
            ProcessingState::from_finalize(&finalize_body(Some("succeeded"))),
            ProcessingState::Ready
        );
        assert_eq!(
            ProcessingState::from_status(&finalize_body(Some("succeeded"))),
            ProcessingState::Ready
        );
        assert!(matches!(
            ProcessingState::from_finalize(&finalize_body(Some("in_progress"))),
            ProcessingState::Waiting { .. }
        ));
        assert!(matches!(
            ProcessingState::from_status(&finalize_body(Some("failed"))),
            ProcessingState::Failed { .. }
        ));
    }

    #[test]
    fn a_v2_media_id_is_unwrapped_from_data() {
        assert_eq!(
            media_id_from(&json!({"data": {"id": "123"}})).expect("id"),
            "123"
        );
        // The v1.1 spellings still work.
        assert_eq!(
            media_id_from(&json!({"media_id_string": "456"})).expect("id"),
            "456"
        );
        assert_eq!(media_id_from(&json!({"media_id": 789})).expect("id"), "789");
        assert!(media_id_from(&json!({"data": {}})).is_err());
    }

    #[test]
    fn the_endpoints_are_all_on_the_v2_root() {
        let endpoints = Endpoints::default();
        assert_eq!(
            endpoints.media_initialize(),
            "https://api.x.com/2/media/upload/initialize"
        );
        assert_eq!(
            endpoints.media_append("17"),
            "https://api.x.com/2/media/upload/17/append"
        );
        assert_eq!(
            endpoints.media_finalize("17"),
            "https://api.x.com/2/media/upload/17/finalize"
        );
        assert_eq!(
            endpoints.media_status("17"),
            "https://api.x.com/2/media/upload?command=STATUS&media_id=17"
        );
        assert_eq!(endpoints.tweets(), "https://api.x.com/2/tweets");
    }

    #[test]
    fn the_poll_wait_is_clamped() {
        assert_eq!(0u64.clamp(MIN_POLL_WAIT_SECS, MAX_POLL_WAIT_SECS), 1);
        assert_eq!(5u64.clamp(MIN_POLL_WAIT_SECS, MAX_POLL_WAIT_SECS), 5);
        assert_eq!(9_999u64.clamp(MIN_POLL_WAIT_SECS, MAX_POLL_WAIT_SECS), 60);
    }
}
