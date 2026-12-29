//! The X [`DestinationPublisher`]: `POST /2/tweets` (and the chunked media
//! upload behind it) over `xpst-provider-x`'s existing client.
//!
//! Design §5 tranche 6. What this module is, and is not:
//!
//! * **It is an adapter, not a pipeline.** The pipeline owns the order (limits
//!   decision → provider call → honest outcome → state write) and the retry
//!   budget. This module translates one [`DestinationIntent`] into one X publish
//!   and translates the answer back into exactly one [`ProviderOutcome`].
//! * **It never claims what X did not confirm.** `Published` only when
//!   `POST /2/tweets` returned a post id; `Unknown` when the request may have
//!   been written and the answer was lost; `RateLimited` when X said so, with
//!   the reset instant rather than just the sentence.
//! * **It is an ADVISE destination.** X has no per-post visibility mode at all,
//!   so a requested `--visibility` is ignored here — the route plan already
//!   reported the advisory, and refusing here would refuse a post the shipped
//!   engine publishes.
//!
//! ## The blocking/async boundary (design risk #11)
//!
//! `xpst-provider-x`'s `Transport` is **synchronous** (`fn send(&mut self, …)`)
//! because the live implementation is `reqwest::blocking`, and a blocking
//! client panics when it is driven from inside a runtime. The adapter therefore
//! owns the boundary: every provider call runs inside
//! [`tokio::task::spawn_blocking`], and the client is rebuilt inside that
//! closure (it is not `Send` across the await, and it must not be shared with
//! the executor thread). A test drives the adapter from inside a `tokio`
//! runtime to prove the boundary holds.
//!
//! ## Server-side ids are not idempotent
//!
//! X mints the tweet id, so a retry after a lost answer can publish a second
//! post. A lost answer is therefore `Unknown` (never `Failed`), and
//! [`DestinationPublisher::reconcile`] answers `Unknown`: X has no read-back
//! that is a function of the delivery key, so the destination stays blocked
//! rather than retried blind (design risk #6 / #10).

use std::path::PathBuf;

use async_trait::async_trait;
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent};
use xpst_pipeline::outcome::FailureClass;
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome, ReconcileOutcome};
use xpst_provider_x::{
    Credentials, Endpoints, Media, PublishRequest, Request, Response, Transport, TransportError,
    XError, XPublisher,
};

/// The platform id this adapter publishes to.
pub const PLATFORM: &str = "x";

/// The sentence the shipped uploader raises when the OAuth 1.0a quartet is
/// missing (`XUploader._post_text_api_v2`).
pub const NOT_CONFIGURED: &str =
    "X_API_V2_NOT_CONFIGURED: Set api_key, api_secret, access_token and \
                                  access_token_secret in config, or switch auth_mode to 'cookies'.";

/// The sentence the shipped `SessionManager.get_x_client` raises when no cookie
/// jar is stored — the cookie-mode MEDIA path's own failure
/// (`XUploader._upload_twikit`'s generic `except` wraps it as `X_UPLOAD_ERROR: …`).
pub const COOKIES_NOT_FOUND: &str = "X_UPLOAD_ERROR: X cookies not found. Run: xpst auth x";

/// The same fact on the TEXT path.
///
/// `XUploader._text_failure`'s generic fallback wraps the identical
/// `SessionManager` sentence as `X_POST_TEXT_ERROR: …`, so a text post that has
/// no cookie jar reports a different document from a video post that has none.
/// Both are the shipped engine's own text; the route decides which.
pub const COOKIES_NOT_FOUND_TEXT: &str = "X_POST_TEXT_ERROR: X cookies not found. Run: xpst auth x";

/// The sentence the shipped uploader raises when the session is gone.
pub const SESSION_EXPIRED: &str = "X_SESSION_EXPIRED: Run 'xpst auth x'";

/// The sentence the shipped uploader raises for a throttle.
pub const RATE_LIMITED: &str = "X_RATE_LIMITED: Too many requests, try again later";

/// The sentence the shipped uploader raises when X already has the text.
///
/// `XUploader._text_failure` maps a `duplicate` error to this sentence, and the
/// shipped document reports it as the row's `error` — so the adapter carries it
/// on the duplicate outcome's detail channel and the report serves it.
pub const DUPLICATE_TEXT: &str = "X_DUPLICATE_TEXT: X already has a post with this exact text, so \
                                  nothing new was published.";

/// The sentence the shipped uploader raises for a text post that failed.
///
/// `upload_service.upload_text_to_platform` wraps whatever the uploader raised
/// in `Text post failed: {truncate_error(str(e))}`, and the shipped document
/// reports that wrapped sentence. Reproduced verbatim so the document matches.
pub const TEXT_POST_FAILED: &str = "Text post failed: ";

/// The sentence the shipped uploader raises for a caption past X's limit.
///
/// `XUploader._text_limit_violation` (the media path) spells the code
/// `X_CAPTION_TOO_LONG`; the text path's `_text_limit_violation` spells it
/// `X_TEXT_TOO_LONG`. Both are the uploader's own words, so both are here.
pub const CAPTION_TOO_LONG: &str = "X_CAPTION_TOO_LONG";

/// The X destination, as the pipeline sees it.
///
/// Generic over the transport so the same adapter runs against the live
/// blocking HTTP stack and against a scripted fake with no code path
/// difference. The transport is a **factory** rather than a value because the
/// blocking client cannot cross the `spawn_blocking` boundary: each call builds
/// its own inside the blocking task.
pub struct XPublisherAdapter<F> {
    /// Builds the transport for one call, inside the blocking task.
    ///
    /// `Arc` because the closure has to be moved into `spawn_blocking`, which
    /// requires `'static`: a borrowed `&F` cannot cross the boundary.
    transport: std::sync::Arc<F>,
    credentials: Credentials,
    endpoints: Endpoints,
    /// The account handle this adapter publishes as (`accounts.x.username`).
    ///
    /// The client's cross-account duplicate ledger is keyed by account, and the
    /// shipped engine charges a publish to the configured handle. The intent
    /// carries only the platform id, so the handle is supplied at construction —
    /// recording every X publish under the literal `"x"` would make the ledger
    /// unable to tell two accounts apart.
    account: String,
}

impl<F: Clone> Clone for XPublisherAdapter<F> {
    fn clone(&self) -> Self {
        Self {
            transport: std::sync::Arc::clone(&self.transport),
            credentials: self.credentials.clone(),
            endpoints: self.endpoints.clone(),
            account: self.account.clone(),
        }
    }
}

impl<F> XPublisherAdapter<F> {
    /// Wrap a transport factory and the OAuth 1.0a credentials.
    #[must_use]
    pub fn new(transport: F, credentials: Credentials) -> Self {
        Self {
            transport: std::sync::Arc::new(transport),
            credentials,
            endpoints: Endpoints::default(),
            account: PLATFORM.to_owned(),
        }
    }

    /// Publish as `account` (the configured handle), for the duplicate ledger.
    #[must_use]
    pub fn with_account(mut self, account: impl Into<String>) -> Self {
        self.account = account.into();
        self
    }

    /// Point the client at another host pair (a test's fake, or a proxy).
    #[must_use]
    pub fn with_endpoints(mut self, endpoints: Endpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// The account handle this adapter publishes as.
    #[must_use]
    pub fn account(&self) -> &str {
        &self.account
    }

    /// The credentials this adapter signs with.
    #[must_use]
    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }
}

/// The `ProviderOutcome` for one `XError`.
///
/// The shipped uploader's own sentences are reproduced where it has one
/// (`X_RATE_LIMITED`, `X_SESSION_EXPIRED`, `X_DUPLICATE_TEXT`), because the
/// document a surface serves carries them and a caller branches on the code.
///
/// `text_post` says which shipped path produced the answer: the text path wraps
/// every failure in `Text post failed: …` (`upload_text_to_platform`), the media
/// path does not. The two are different documents for the same fault, so the
/// wrapper is applied here rather than guessed at report time.
fn outcome_for(error: XError, text_post: bool) -> ProviderOutcome {
    let wrap = |detail: String| -> String {
        if text_post {
            xpst_core::errors::truncate_error(&format!("{TEXT_POST_FAILED}{detail}"))
        } else {
            xpst_core::errors::truncate_error(&detail)
        }
    };
    match error {
        XError::RateLimited {
            reset_at,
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
            metadata.insert("status".to_owned(), serde_json::json!(429));
            if let Some(reset_at) = reset_at {
                metadata.insert("reset_at".to_owned(), serde_json::json!(reset_at));
            }
            ProviderOutcome::RateLimited {
                retry_after_ms,
                // The shipped sentence, with X's own detail appended so the
                // reset instant is not lost.
                detail: wrap(format!("{RATE_LIMITED} ({detail})")),
                metadata,
            }
        }
        XError::NeedsReauth { detail } => ProviderOutcome::Failed {
            class: FailureClass::Permanent,
            code: "X_NEEDS_REAUTH".to_owned(),
            detail: wrap(format!("{SESSION_EXPIRED} ({detail})")),
            metadata: serde_json::json!({"code": "auth"}),
            // The shipped `X_SESSION_EXPIRED` result declares `retryable=False`.
            declared_retryable: true,
        },
        // X refused the post because the same content already exists. Nothing
        // new was published, so reporting success would be a lie — but the
        // pipeline's `Duplicate` carries no detail field, and the shipped
        // document reports the uploader's sentence as the row's `error`. The
        // sentence is therefore carried on the outcome's own detail channel and
        // the report serves it.
        XError::DuplicatePost { detail } => {
            let _ = detail;
            ProviderOutcome::Duplicate {
                existing_post_id: None,
                detail: Some(wrap(DUPLICATE_TEXT.to_owned())),
            }
        }
        XError::TextTooLong { measured, limit } => ProviderOutcome::Refused {
            code: if text_post {
                "X_TEXT_TOO_LONG".to_owned()
            } else {
                CAPTION_TOO_LONG.to_owned()
            },
            detail: if text_post {
                format!(
                    "X_TEXT_TOO_LONG: {measured} characters exceeds the {limit}-character limit \
                     for x; xPST will not truncate a post. Shorten the text."
                )
            } else {
                format!(
                    "X_CAPTION_TOO_LONG: {measured} characters exceeds the {limit}-character \
                     limit for x; xPST will not truncate it. Shorten the caption, or give x its \
                     own with --caption-for x='…' (MCP: overrides)."
                )
            },
        },
        XError::TextEmpty => ProviderOutcome::Refused {
            code: "X_TEXT_EMPTY".to_owned(),
            detail: "X_TEXT_EMPTY: a text post cannot be empty.".to_owned(),
        },
        XError::Transport { detail } => {
            // A transport failure is the one case where the request may have
            // been written and the answer lost: X mints the id, so a retry can
            // duplicate. It is `Unknown`, never `Failed`.
            ProviderOutcome::Unknown {
                detail: wrap(format!(
                    "no response arrived for the publish ({detail}); the post may have been \
                     created. The outcome is unconfirmed: read the account back before retrying, \
                     because a blind retry can publish a second post."
                )),
                code: Some("X_PUBLISH_UNCONFIRMED".to_owned()),
                metadata: serde_json::Map::new(),
            }
        }
        // `H-03`: the client already decided this one may have landed — a
        // timeout, a post-send I/O failure, a 502/503/504 or a truncated 2xx on
        // `POST /2/tweets`. It is `Unknown` for the same reason a transport
        // failure is, and the media ids travel with it so the operator can find
        // the upload.
        XError::Unconfirmed { detail, media_ids } => {
            let mut metadata = serde_json::Map::new();
            if !media_ids.is_empty() {
                metadata.insert("media_ids".to_owned(), serde_json::json!(media_ids));
            }
            ProviderOutcome::Unknown {
                detail: wrap(format!(
                    "{detail}. The outcome is unconfirmed: read the account back before retrying, \
                     because a blind retry can publish a second post."
                )),
                code: Some("X_PUBLISH_UNCONFIRMED".to_owned()),
                metadata,
            }
        }
        other => {
            let code = other.code().to_owned();
            let retryable = other.retryable();
            let detail = wrap(other.to_string());
            ProviderOutcome::Failed {
                class: if retryable {
                    FailureClass::Retryable
                } else {
                    FailureClass::Permanent
                },
                code,
                detail,
                metadata: serde_json::json!({"code": other.code()}),
                // The shipped `X_POST_TEXT_ERROR` result declares no
                // retryability, so the row carries neither key.
                declared_retryable: false,
            }
        }
    }
}

/// The `PublishRequest` for one intent.
fn request_for(intent: &DestinationIntent, account: &str) -> PublishRequest {
    let mut request = PublishRequest::text(account, intent.caption.clone());
    if let Some(first) = intent.media.first() {
        let path = xpst_config::expand_home(&first.path);
        request = request
            .with_media(Media::from_path(PathBuf::from(path)))
            // The cross-account duplicate rule needs an identity for a media
            // post; the delivery key's content hash is exactly that identity.
            .with_asset_key(intent.key.as_str());
    }
    request
}

/// Known-id readback + delete wiring (M1.3 chunk C4).
///
/// The pipeline trait has no delete method yet (surface wiring is chunk
/// C10), so these inherent methods expose the provider-level operations
/// on the adapter with the same spawn_blocking boundary as publish:
/// the blocking client is built inside the blocking task, never on a
/// runtime thread.
impl<F, T, E> XPublisherAdapter<F>
where
    F: Fn() -> Result<T, E> + Send + Sync + 'static,
    T: Transport + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    /// Read back one known tweet id: Found / Absent / Unknown.
    pub async fn readback_known_id(&self, post_id: &str) -> ReconcileOutcome {
        let credentials = self.credentials.clone();
        let endpoints = self.endpoints.clone();
        let build = std::sync::Arc::clone(&self.transport);
        let id = post_id.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            let transport =
                build().map_err(|error| format!("could not build the HTTP client: {error}"))?;
            let mut publisher = XPublisher::new(transport, credentials).with_endpoints(endpoints);
            Ok::<xpst_provider_x::Readback, String>(publisher.readback_tweet(&id))
        })
        .await;
        match result {
            Ok(Ok(xpst_provider_x::Readback::Found)) => ReconcileOutcome::Found {
                post_id: post_id.to_owned(),
                url: Some(format!("https://x.com/i/status/{post_id}")),
            },
            Ok(Ok(xpst_provider_x::Readback::Absent)) => ReconcileOutcome::Absent,
            Ok(Ok(xpst_provider_x::Readback::Unknown {
                detail,
                retry_after_ms,
            })) => ReconcileOutcome::unknown_with_retry_after(detail, retry_after_ms),
            Ok(Err(detail)) => ReconcileOutcome::unknown(detail),
            Err(error) => ReconcileOutcome::unknown(format!(
                "the blocking readback task ended without an answer ({error})"
            )),
        }
    }

    /// Delete one known tweet id. The provider outcome is returned
    /// verbatim: Deleted { already_absent } or Pending -- never a
    /// fabricated success.
    pub async fn delete_known_id(&self, post_id: &str) -> xpst_provider_x::DeleteOutcome {
        let credentials = self.credentials.clone();
        let endpoints = self.endpoints.clone();
        let build = std::sync::Arc::clone(&self.transport);
        let id = post_id.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            let transport =
                build().map_err(|error| format!("could not build the HTTP client: {error}"))?;
            let mut publisher = XPublisher::new(transport, credentials).with_endpoints(endpoints);
            Ok::<xpst_provider_x::DeleteOutcome, String>(publisher.delete_tweet(&id))
        })
        .await;
        match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(detail)) => xpst_provider_x::DeleteOutcome::Pending {
                detail,
                retry_after_ms: None,
            },
            Err(error) => xpst_provider_x::DeleteOutcome::Pending {
                detail: format!("the blocking delete task ended without an answer ({error})"),
                retry_after_ms: None,
            },
        }
    }
}

#[async_trait]
impl<F, T, E> DestinationPublisher for XPublisherAdapter<F>
where
    F: Fn() -> Result<T, E> + Send + Sync + 'static,
    T: Transport + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    fn platform(&self) -> &str {
        PLATFORM
    }

    async fn publish(&self, intent: &DestinationIntent) -> ProviderOutcome {
        // ── The uploader-side content check (design §2.4) ──────────────────
        //
        // X publishes text and video; a carousel or a thread has no path here.
        // Refusing rather than trusting the route planner is the second check.
        if !matches!(
            intent.content_type,
            xpst_core::content::ContentType::Text | xpst_core::content::ContentType::Video
        ) {
            return ProviderOutcome::Refused {
                code: "X_CONTENT_UNSUPPORTED".to_owned(),
                detail: format!(
                    "x publishes text and video; a {} post has no path in this adapter",
                    intent.content_type.as_str()
                ),
            };
        }

        // ── The blocking boundary ──────────────────────────────────────────
        //
        // `xpst-provider-x`'s transport is synchronous and its live
        // implementation is `reqwest::blocking`, which panics if it is driven
        // from a runtime thread. The whole provider call therefore runs on the
        // blocking pool, and the client is built there — never carried across
        // the await.
        let credentials = self.credentials.clone();
        let endpoints = self.endpoints.clone();
        let request = request_for(intent, &self.account);
        // The shipped text path (`upload_text_to_platform`) wraps every failure
        // in `Text post failed: …`; the media path does not. The two are
        // different documents for the same fault, so the adapter records which
        // one produced the answer.
        let text_post = intent.media.is_empty();
        let text_length = intent.caption.chars().count();
        let build = std::sync::Arc::clone(&self.transport);
        let result = tokio::task::spawn_blocking(move || {
            // The client is built HERE, on the blocking pool: `reqwest::blocking`
            // panics if it is constructed or driven from a runtime thread.
            let transport = build().map_err(|error| XError::Transport {
                detail: format!("could not build the HTTP client: {error}"),
            })?;
            let mut publisher = XPublisher::new(transport, credentials).with_endpoints(endpoints);
            publisher.publish(&request)
        })
        .await;

        match result {
            Ok(Ok(published)) => {
                // The shipped `UploadResult.metadata` for a publish, which the
                // MCP document serves verbatim: the text path reports
                // `{text_length, content_type, auth_mode}`, the media path
                // `{caption_length, media_id, auth_mode}`.
                let mut metadata = serde_json::Map::new();
                if text_post {
                    metadata.insert("text_length".to_owned(), serde_json::json!(text_length));
                    metadata.insert("content_type".to_owned(), serde_json::json!("text"));
                } else {
                    // The shipped media path reports `{caption_length, media_id,
                    // auth_mode}`. The media id is minted by X's INIT and the
                    // client does not surface it, so it is not fabricated here:
                    // the two fields this engine can prove are served, and the
                    // ledger recorded the missing one.
                    metadata.insert("caption_length".to_owned(), serde_json::json!(text_length));
                }
                metadata.insert("auth_mode".to_owned(), serde_json::json!("api_v2"));
                ProviderOutcome::Published {
                    post_id: published.post_id,
                    url: Some(published.url),
                    cid: None,
                    handle: None,
                    metadata,
                }
            }
            Ok(Err(error)) => outcome_for(error, text_post),
            // The blocking task itself died (a panic in the transport). The
            // request may have been written, so this is unconfirmed, not failed.
            Err(error) => ProviderOutcome::Unknown {
                detail: xpst_core::errors::truncate_error(&format!(
                    "the blocking publish task ended without an answer ({error}); the post may \
                     have been created, so the outcome is unconfirmed"
                )),
                code: Some("X_PUBLISH_UNCONFIRMED".to_owned()),
                metadata: serde_json::Map::new(),
            },
        }
    }

    /// X has no read-back that is a function of the delivery key.
    ///
    /// The tweet id is minted server-side and the key carries only the content
    /// hash, so there is nothing to look up. `Unknown` is the honest answer and
    /// keeps the destination blocked rather than retried blind.
    async fn reconcile(&self, key: &DeliveryKey) -> ReconcileOutcome {
        ReconcileOutcome::unknown(format!(
            "x mints the post id, so {} cannot be looked up from the delivery key alone; the \
             attempt stays unconfirmed until a read-back names it",
            key.as_str()
        ))
    }
}

/// The transport error a caller sees when a live publish cannot even start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    #[error("x: {0}")]
    Transport(String),
    #[error("x: {0}")]
    Credential(String),
}

/// Build the live adapter for a configured account.
///
/// The credentials are the OAuth 1.0a quartet the shipped `api_v2` path reads
/// from `accounts.x` (`api_key`, `api_secret`, `access_token`,
/// `access_token_secret`). Nothing here dials: the transport is built on the
/// first publish, inside the blocking task.
pub fn live_publisher(
    credentials: Credentials,
    account: &str,
) -> Result<LivePublisher, AdapterError> {
    if !credentials.is_complete() {
        return Err(AdapterError::Credential(NOT_CONFIGURED.to_owned()));
    }
    // A plain `fn` pointer, so the adapter's type is nameable (a
    // `Box<dyn DestinationPublisher>` needs a concrete type) and the client is
    // built **inside** the blocking task — `reqwest::blocking::Client` must not
    // be constructed on a runtime thread.
    let adapter: LivePublisher = XPublisherAdapter::new(live_transport, credentials);
    Ok(adapter.with_account(account))
}

/// The production transport factory: one blocking HTTP client per call.
fn live_transport() -> Result<
    xpst_provider_x::HttpTransport<xpst_provider::http::ReqwestBlockingAdapter>,
    TransportError,
> {
    xpst_provider_x::HttpTransport::live()
}

/// The live adapter's concrete type.
pub type LivePublisher = XPublisherAdapter<
    fn() -> Result<
        xpst_provider_x::HttpTransport<xpst_provider::http::ReqwestBlockingAdapter>,
        TransportError,
    >,
>;

/// A `Transport` that answers from a script, for the behaviour proof.
///
/// It validates every canned response against the endpoint's documented shape
/// (`xpst_provider_x::shapes`), so a fake that answers the media `APPEND` — a
/// `204` with no body — with a JSON object fails as a contradiction between the
/// test and X's protocol. That is the defect that shipped once already.
#[derive(Default, Clone)]
pub struct ScriptedTransport {
    /// Shared with every clone, so the adapter the pipeline holds and the handle
    /// the test keeps are the same transport.
    requests: std::sync::Arc<std::sync::Mutex<Vec<Request>>>,
    script: std::sync::Arc<
        std::sync::Mutex<std::collections::VecDeque<Result<Response, TransportError>>>,
    >,
}

impl ScriptedTransport {
    /// Answer from `steps`, in order.
    #[must_use]
    pub fn scripted(steps: Vec<Result<Response, TransportError>>) -> Self {
        Self {
            requests: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            script: std::sync::Arc::new(std::sync::Mutex::new(steps.into())),
        }
    }

    /// Every request the client sent, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<Request> {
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
    fn send(&mut self, request: &Request) -> Result<Response, TransportError> {
        self.requests
            .lock()
            .expect("scripted transport lock")
            .push(request.clone());
        let next = self
            .script
            .lock()
            .expect("scripted transport script lock")
            .pop_front()
            .unwrap_or_else(|| {
                Err(TransportError::PostSendIo(
                    "the scripted transport had no response scripted".to_owned(),
                ))
            });
        if let Ok(response) = &next {
            validate_shape(request, response);
        }
        next
    }
}

/// Check a canned response against the endpoint's documented shape.
fn validate_shape(request: &Request, response: &Response) {
    let shape = xpst_provider_x::shapes::shape_for(request).unwrap_or_else(|| {
        panic!(
            "{} {} has no documented response shape; add it to \
             xpst_provider_x::shapes::ENDPOINT_SHAPES before faking a reply",
            request.method, request.url
        )
    });
    if let Err(violation) = shape.accepts(response.status, &response.body) {
        panic!("{violation}\n  request: {request:?}");
    }
}

/// The `204 No Content` answer X's media `APPEND` returns.
///
/// Exposed so a test scripts the *documented* shape rather than inventing one:
/// the endpoint answers with no body at all, and a fake that returns
/// `200 {"media_id": …}` here is the defect this module exists to prevent.
#[must_use]
pub fn append_no_content() -> Response {
    Response::new(204, Vec::new())
}

/// The `INIT` answer: `202` with a JSON body carrying the media id.
#[must_use]
pub fn init_accepted(media_id: &str) -> Response {
    Response::new(
        202,
        serde_json::json!({"media_id": media_id.parse::<u64>().unwrap_or(1), "media_id_string": media_id})
            .to_string(),
    )
}

/// The `FINALIZE` answer: `200` with a JSON body. No `processing_info` means
/// "ready" for a still image and "not confirmed" for a video, which is why the
/// client reads it rather than assuming.
#[must_use]
pub fn finalize_ready(media_id: &str) -> Response {
    Response::new(
        200,
        serde_json::json!({
            "media_id": media_id.parse::<u64>().unwrap_or(1),
            "media_id_string": media_id,
            "processing_info": {"state": "succeeded"},
        })
        .to_string(),
    )
}

/// The `POST /2/tweets` answer: `201` with `data.id`.
#[must_use]
pub fn tweet_created(post_id: &str) -> Response {
    Response::new(
        201,
        serde_json::json!({"data": {"id": post_id}}).to_string(),
    )
}

/// A `429` with X's reset header.
#[must_use]
pub fn rate_limited(retry_after_seconds: u64) -> Response {
    Response::new(429, "Too Many Requests")
        .with_header("retry-after", retry_after_seconds.to_string())
}
