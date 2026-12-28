//! The publish sequence: container → (poll) → `threads_publish` → permalink.
//!
//! Meta's Threads contract is the same container model as Instagram's, on a
//! different host and with a different media transport:
//!
//! * **Text** — `POST /<user-id>/threads` with `media_type=TEXT` and `text`,
//!   then `POST /<user-id>/threads_publish` with `creation_id`. No media, no
//!   poll: a text container is ready as soon as it is created.
//! * **Video** — `POST /<user-id>/threads` with `media_type=VIDEO`, `video_url`
//!   and `text`; then `GET /<container-id>?fields=status,error_message` until
//!   Meta reports `FINISHED` (or `PUBLISHED`); then `threads_publish`. The
//!   create call only acknowledges the container — publishing an unprocessed
//!   container is what produces Meta's opaque `400 media not found`, and the
//!   status call is the only place Meta says *why* processing failed
//!   (`error_message`, e.g. `FAILED_DOWNLOADING_VIDEO`).
//! * **Permalink** — `GET /<media-id>?fields=permalink` after a publish. A
//!   failed lookup never turns a published post into an error: the fallback URL
//!   is built from the media id, and a real identifier alone is proof of
//!   publication.
//!
//! # There is no upload
//!
//! Threads has no binary or resumable upload endpoint: the container takes a
//! `video_url` and Meta fetches it from a public server. A local file is
//! therefore refused at preflight with the shared `THREADS_NEEDS_URL` code and
//! sentence — before any request is made, never after a container exists.
//!
//! # Every wait is bounded
//!
//! Meta's guidance is "poll no more than ~5 minutes". The default policy is the
//! Python reference's backoff ladder: first delay 2 s, doubling, capped at 60 s,
//! with a 300 s total budget. The wait is a `tokio::time::sleep`, so `SIGINT`,
//! a graceful shutdown and a `tokio::time::timeout` all interrupt it
//! immediately.
//!
//! # `threads_publish` has no idempotency key
//!
//! It is the call that creates the post. A lost answer therefore cannot be
//! reported as a failure — that invites the retry that duplicates the post — and
//! it cannot be reported as published, because nobody saw a media id. That is
//! [`PublishError::Unconfirmed`], carrying the container id, and
//! [`Publisher::resume_publish`] finishes the job by reading the container back
//! *before* publishing again. A poll that runs out of budget is the same shape:
//! the container exists and has not been published, so it is `Unconfirmed` too.

use std::fmt;
use std::time::{Duration, Instant};

use serde_json::Value;
use xpst_provider::contract::DeleteReport;
use xpst_provider::http::redact_url;
use xpst_provider::{Candidate, Operation, Platform, Reconciliation, Unconfirmed};

use crate::capability;
use crate::classify::{self, head};
use crate::error::{PublishError, Refusal, Stage};
use crate::limits;
use crate::media::{MediaMeasurements, MediaSource};
use crate::transport::{HttpRequest, Transport};

/// The Graph API version every URL in this crate is built from.
///
/// Mirrors `src/xpst/platforms/threads.py::THREADS_API_VERSION` so the two
/// engines cannot disagree about which version they call.
pub const GRAPH_API_VERSION: &str = "v1.0";

/// The Threads Graph host.
///
/// Mirrors `src/xpst/platforms/threads.py::THREADS_API_BASE`. Note the host is
/// `graph.threads.net`, distinct from Instagram's `graph.facebook.com`.
pub const GRAPH_API_BASE: &str = "https://graph.threads.net";

/// Where the Graph endpoints live. Injectable so a test — or a later redirect
/// through a proxy — never has to rewrite URLs by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// `https://graph.threads.net/v1.0`.
    pub graph: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            graph: format!("{GRAPH_API_BASE}/{GRAPH_API_VERSION}"),
        }
    }
}

/// What the caller must already have: a long-lived Threads access token with
/// `threads_content_publish` and the Threads user id.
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
/// The ladder is the Python reference's: the first delay is short so a container
/// that is already ready publishes without a needless wait, each subsequent
/// delay doubles, and the interval is capped at Meta's suggested 60 s. The total
/// budget is Meta's "no more than ~5 minutes".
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

/// What the caller wants published.
#[derive(Debug, Clone, PartialEq)]
pub enum ThreadsPost {
    /// A text-only post: a `media_type=TEXT` container with `text`.
    Text { text: String },
    /// A video post: a `media_type=VIDEO` container with `video_url` and
    /// `text`. The source must be a public URL; a local file is refused.
    Video {
        source: MediaSource,
        measurements: MediaMeasurements,
        text: String,
    },
}

impl ThreadsPost {
    /// The text this post carries (the post body, or the video's caption).
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Text { text } | Self::Video { text, .. } => text,
        }
    }

    /// The media source, when the post has media.
    #[must_use]
    pub fn source(&self) -> Option<&MediaSource> {
        match self {
            Self::Text { .. } => None,
            Self::Video { source, .. } => Some(source),
        }
    }
}

/// One publish request.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishRequest {
    pub post: ThreadsPost,
    /// Posts this account published in the last 24 hours, as far as the caller
    /// knows. The 250/24h cap is enforced server-side by Meta; this is the local
    /// guard that stops before a container is created.
    pub posts_in_last_24h: u32,
}

/// What a successful publish produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReceipt {
    /// The Threads media id returned by `threads_publish`.
    ///
    /// `None` means the publication was proven another way — the container's own
    /// `PUBLISHED` status, seen by [`Publisher::resume_publish`] — and the media
    /// id has to be looked up. It is never `None` for a publish that received
    /// Meta's answer, and [`Self::container_id`] identifies the post either way.
    pub media_id: Option<String>,
    /// The container that was published.
    pub container_id: String,
    /// The public permalink, from Meta when it answered, else the id-based
    /// fallback.
    pub permalink: String,
    /// How many status checks this call spent waiting for processing.
    pub status_polls: u32,
}

/// The account identity, from `GET /<user-id>?fields=id,username`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub id: String,
    pub username: String,
}

/// A published post, read back from `GET /<media-id>?fields=id,permalink,media_type,text,timestamp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaReadback {
    pub id: String,
    pub permalink: Option<String>,
    pub media_type: Option<String>,
    pub text: Option<String>,
    pub timestamp: Option<String>,
}

/// The state a container reported.
///
/// Every documented value has its own variant. A state this crate does not know
/// is treated as "not ready yet" so a new Meta state cannot be mistaken for
/// success.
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
    /// A state this crate does not know. Treated as "not ready yet".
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
        match &request.post {
            ThreadsPost::Text { text } => {
                if let Some(refusal) = limits::text_violation(text) {
                    return Err(refusal);
                }
                Ok(())
            }
            ThreadsPost::Video {
                source,
                measurements,
                text,
            } => {
                // The capability question comes first: a local file cannot be
                // published at all, so "host it at a URL" is the actionable
                // answer even when the file is also missing or too long.
                if let Some(refusal) = capability::local_video_refusal(source) {
                    return Err(refusal);
                }
                if let Some(refusal) = limits::public_url_violation(source) {
                    return Err(refusal);
                }
                if let Some(refusal) = limits::caption_violation(text) {
                    return Err(refusal);
                }
                if let Some(refusal) = limits::video_violation(source.local_path(), measurements) {
                    return Err(refusal);
                }
                Ok(())
            }
        }
    }

    /// Publish, refusing locally when the request cannot succeed.
    pub async fn publish(&self, request: PublishRequest) -> Result<PublishReceipt, PublishError> {
        self.preflight(&request)?;

        match &request.post {
            ThreadsPost::Text { text } => self.publish_text(text).await,
            ThreadsPost::Video {
                source,
                measurements: _,
                text,
            } => self.publish_video(source, text).await,
        }
    }

    async fn publish_text(&self, text: &str) -> Result<PublishReceipt, PublishError> {
        let container_id = self
            .create_container(vec![
                ("media_type".to_string(), "TEXT".to_string()),
                ("text".to_string(), text.to_string()),
            ])
            .await?;
        // A text container is ready as soon as it is created: the Python
        // reference publishes it without a status poll, and Meta's own example
        // does the same.
        let media_id = self.publish_container(&container_id).await?;
        let permalink = self.fetch_permalink(&media_id).await;
        Ok(PublishReceipt {
            media_id: Some(media_id),
            container_id,
            permalink,
            status_polls: 0,
        })
    }

    async fn publish_video(
        &self,
        source: &MediaSource,
        text: &str,
    ) -> Result<PublishReceipt, PublishError> {
        // `preflight` refused a local file already; the unwrap-shaped branch
        // keeps the type system honest about it without inventing a URL.
        let Some(url) = source.public_url() else {
            return Err(capability::local_video_refusal(source)
                .unwrap_or_else(|| {
                    Refusal::new(
                        "THREADS_NEEDS_URL",
                        "Threads videos need a public URL; a local file cannot be published.",
                    )
                })
                .into());
        };

        let container_id = self
            .create_container(vec![
                ("media_type".to_string(), "VIDEO".to_string()),
                ("video_url".to_string(), url.to_string()),
                ("text".to_string(), text.to_string()),
            ])
            .await?;
        let status_polls = self.poll_container(&container_id).await?;
        let media_id = self.publish_container(&container_id).await?;
        let permalink = self.fetch_permalink(&media_id).await;
        Ok(PublishReceipt {
            media_id: Some(media_id),
            container_id,
            permalink,
            status_polls,
        })
    }

    /// `POST /<user-id>/threads` — create a media container.
    async fn create_container(
        &self,
        params: Vec<(String, String)>,
    ) -> Result<String, PublishError> {
        let url = format!(
            "{}/{}/threads",
            self.endpoints.graph, self.credentials.user_id
        );
        let request = HttpRequest::post_form(url, self.with_token(params));
        let value = self.send_json(Stage::CreateContainer, request).await?;
        self.required_string(&value, "id", Stage::CreateContainer)
    }

    /// `POST /<user-id>/threads_publish` — the call that creates the post.
    ///
    /// Every ambiguity here is [`PublishError::Unconfirmed`] carrying the
    /// container id, because Meta has no idempotency key: a 5xx, a timeout, a
    /// truncated 2xx or a 2xx without an `id` may all have committed. Only a
    /// failure that provably never left the process is a plain
    /// [`PublishError::Transport`].
    async fn publish_container(&self, container_id: &str) -> Result<String, PublishError> {
        let url = format!(
            "{}/{}/threads_publish",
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
                        "threads_publish for container {container_id} was written and no answer \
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
                        "threads_publish for container {container_id} answered HTTP {} ({}); \
                         Meta may have published it before failing.",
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
                        "threads_publish for container {container_id} answered {} with a body \
                         that is not JSON ({}); Meta may have published it.",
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
                    "threads_publish for container {container_id} answered {} without a media id \
                     ({}); Meta may have published it.",
                    response.status,
                    head(&response.body)
                ),
            )),
        }
    }

    /// The `Unconfirmed` outcome for a `threads_publish` that may have landed.
    fn unconfirmed_publish(&self, container_id: &str, detail: String) -> PublishError {
        PublishError::Unconfirmed(Unconfirmed::new(
            Platform::Threads,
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
    /// would produce `?fields=status&fields=status` — Meta reads the first and
    /// ignores the second.
    fn container_status_endpoint(&self, container_id: &str) -> String {
        format!("{}/{container_id}", self.endpoints.graph)
    }

    /// The read-back URL a reconciliation record names, for a human or an agent
    /// to open. Display only — never sent as-is.
    fn container_status_url(&self, container_id: &str) -> String {
        format!(
            "{}/{container_id}?fields=status,error_message",
            self.endpoints.graph
        )
    }

    /// The `GET` that answers "what state is this container in?".
    async fn container_state(&self, container_id: &str) -> Result<ContainerState, PublishError> {
        let request = HttpRequest::get(self.container_status_endpoint(container_id), {
            let mut query = vec![("fields".to_string(), "status,error_message".to_string())];
            query.push((
                "access_token".to_string(),
                self.credentials.access_token.clone(),
            ));
            query
        });
        let value = self.send_json(Stage::PollStatus, request).await?;
        Ok(read_container_state(&value))
    }

    /// Poll a container until it is ready, or report why it never will be.
    ///
    /// The ladder is the Python reference's: the first delay is
    /// [`PollPolicy::first_delay_ms`], each subsequent delay doubles, and the
    /// interval is capped at [`PollPolicy::max_interval_ms`]. The loop stops
    /// when the next sleep would pass [`PollPolicy::max_total_ms`], and the
    /// timeout is [`PublishError::Unconfirmed`] — the container exists and has
    /// not been published, so the caller reads it back instead of creating a
    /// second one.
    ///
    /// A transport failure or a transient response (5xx, 429, `is_transient`)
    /// on a status query is retried until the budget runs out, as the Python
    /// reference does. A non-transient classified response (401, 404, a
    /// permission gap) is returned immediately: retrying a refused token for
    /// five minutes cannot succeed.
    async fn poll_container(&self, container_id: &str) -> Result<u32, PublishError> {
        let started = self.clock.now_ms();
        let mut attempts: u32 = 0;
        let mut delay = self.policy.poll.first_delay_ms;
        let mut last_query_error = String::new();

        loop {
            attempts += 1;
            match self.container_state(container_id).await {
                Ok(state) => match state {
                    // Meta treats both FINISHED and PUBLISHED as ready, and the
                    // Python reference publishes on either; the card's contract
                    // is "poll until FINISHED/PUBLISHED".
                    ContainerState::Finished | ContainerState::Published => return Ok(attempts),
                    ContainerState::Error { detail } => {
                        return Err(PublishError::ContainerFailed { detail })
                    }
                    ContainerState::Expired { detail } => {
                        return Err(PublishError::ContainerExpired { detail })
                    }
                    ContainerState::InProgress { .. } | ContainerState::Unknown { .. } => {
                        last_query_error.clear();
                    }
                },
                Err(PublishError::Transport { detail, .. }) => {
                    last_query_error = detail;
                }
                Err(PublishError::Response { outcome, .. }) if outcome.is_transient() => {
                    last_query_error = format!("{}: {}", outcome.label(), outcome.user_message());
                }
                Err(error) => return Err(error),
            }

            let elapsed = self.clock.now_ms().saturating_sub(started);
            if elapsed.saturating_add(delay) > self.policy.poll.max_total_ms {
                let detail = if last_query_error.is_empty() {
                    format!(
                        "container {container_id} did not reach FINISHED within {} seconds \
                         ({attempts} status checks). The container is still valid for 24 hours, \
                         so it can be resumed — publishing it again would create a second post.",
                        self.policy.poll.max_total_ms / 1000
                    )
                } else {
                    format!(
                        "container {container_id} did not reach FINISHED within {} seconds \
                         ({attempts} status checks). Last status query failed: {last_query_error}. \
                         The container is still valid for 24 hours, so it can be resumed — \
                         publishing it again would create a second post.",
                        self.policy.poll.max_total_ms / 1000
                    )
                };
                return Err(PublishError::Unconfirmed(Unconfirmed::new(
                    Platform::Threads,
                    Operation::PublishContainer,
                    vec![Candidate::container(container_id)],
                    Reconciliation::ReadContainerStatus {
                        container_id: container_id.to_string(),
                        url: self.container_status_url(container_id),
                    },
                    detail,
                )));
            }
            self.clock.sleep_ms(delay).await;
            delay = self.policy.poll.next_delay(delay);
        }
    }

    /// Finish a publish that came back [`PublishError::Unconfirmed`].
    ///
    /// Reads the container back **first**, and publishes only when that
    /// read-back proves the container never produced a post. This is the only
    /// correct order: `threads_publish` has no idempotency key, so publishing
    /// before checking is exactly how a lost response becomes two posts.
    ///
    /// Every documented state is handled:
    ///
    /// * `PUBLISHED` — Meta published it and we never saw the answer. The
    ///   container id is the handle we have; the media id has to be looked up,
    ///   so it is reported as unknown rather than invented.
    /// * `FINISHED` — ready but not published, so publish exactly once.
    /// * `IN_PROGRESS` — still processing; poll to the bound, then publish.
    /// * `ERROR` / `EXPIRED` — terminal, and provably never published.
    /// * anything else, or a failed read — the outcome stays unconfirmed.
    pub async fn resume_publish(
        &self,
        unresolved: &Unconfirmed,
    ) -> Result<PublishReceipt, PublishError> {
        if unresolved.platform != Platform::Threads {
            return Err(PublishError::CannotReconcile {
                detail: format!(
                    "the outcome belongs to {}, not Threads",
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
                permalink: String::new(),
                status_polls: 1,
            }),
            ContainerState::Finished => {
                let media_id = self.publish_container(&container_id).await?;
                let permalink = self.fetch_permalink(&media_id).await;
                Ok(PublishReceipt {
                    media_id: Some(media_id),
                    container_id,
                    permalink,
                    status_polls: 1,
                })
            }
            ContainerState::InProgress { .. } => {
                let polls = self.poll_container(&container_id).await?;
                let media_id = self.publish_container(&container_id).await?;
                let permalink = self.fetch_permalink(&media_id).await;
                Ok(PublishReceipt {
                    media_id: Some(media_id),
                    container_id,
                    permalink,
                    status_polls: polls,
                })
            }
            ContainerState::Error { detail } => Err(PublishError::ContainerFailed { detail }),
            ContainerState::Expired { detail } => Err(PublishError::ContainerExpired { detail }),
            ContainerState::Unknown { raw } => Err(PublishError::Unconfirmed(Unconfirmed::new(
                Platform::Threads,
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

    /// `GET /<media-id>?fields=permalink` — the public permalink.
    ///
    /// A permalink lookup that fails must not turn a published post into an
    /// error: the fallback URL is built from the media id, and a real identifier
    /// alone is proof of publication.
    async fn fetch_permalink(&self, media_id: &str) -> String {
        let request = HttpRequest::get(
            format!("{}/{media_id}", self.endpoints.graph),
            vec![
                ("fields".to_string(), "permalink".to_string()),
                (
                    "access_token".to_string(),
                    self.credentials.access_token.clone(),
                ),
            ],
        );
        if let Ok(response) = self.transport.send(&request).await {
            if classify::classify(&response).is_success() {
                if let Ok(value) = serde_json::from_str::<Value>(&response.body) {
                    if let Some(permalink) = value
                        .get("permalink")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        return permalink.to_string();
                    }
                }
            }
        }
        fallback_permalink(&self.credentials.user_id, media_id)
    }

    /// `GET /<media-id>?fields=id,permalink,media_type,text,timestamp` — read a
    /// published post back.
    pub async fn readback(&self, media_id: &str) -> Result<MediaReadback, PublishError> {
        let request = HttpRequest::get(
            format!("{}/{media_id}", self.endpoints.graph),
            vec![
                (
                    "fields".to_string(),
                    "id,permalink,media_type,text,timestamp".to_string(),
                ),
                (
                    "access_token".to_string(),
                    self.credentials.access_token.clone(),
                ),
            ],
        );
        let value = self.send_json(Stage::Readback, request).await?;
        let id = self.required_string(&value, "id", Stage::Readback)?;
        Ok(MediaReadback {
            id,
            permalink: optional_string(&value, "permalink"),
            media_type: optional_string(&value, "media_type"),
            text: optional_string(&value, "text"),
            timestamp: optional_string(&value, "timestamp"),
        })
    }

    /// `DELETE /<media-id>` — delete a published post.
    ///
    /// A 2xx or a 404 is `Deleted` (404 is the same fact: the post is gone). A
    /// 401, a 429, a 5xx or a transport failure is `Pending` — the post may
    /// still be live, so the local record must not be tombstoned as gone.
    pub async fn delete(&self, post_id: &str) -> DeleteReport {
        let request = HttpRequest::delete(
            format!("{}/{post_id}", self.endpoints.graph),
            vec![(
                "access_token".to_string(),
                self.credentials.access_token.clone(),
            )],
        );
        let response = match self.transport.send(&request).await {
            Ok(response) => response,
            Err(error) => {
                return DeleteReport::pending(
                    post_id,
                    format!("{}: {}", error.kind.as_str(), error.message),
                )
            }
        };
        let outcome = classify::classify(&response);
        if outcome.is_success() || matches!(outcome, classify::ResponseOutcome::NotFound { .. }) {
            return DeleteReport::deleted(post_id);
        }
        DeleteReport::pending(
            post_id,
            format!("{}: {}", outcome.label(), outcome.user_message()),
        )
    }

    /// `GET /<user-id>?fields=id,username` — the account identity, for health.
    pub async fn identity(&self) -> Result<Identity, PublishError> {
        let request = HttpRequest::get(
            format!("{}/{}", self.endpoints.graph, self.credentials.user_id),
            vec![
                ("fields".to_string(), "id,username".to_string()),
                (
                    "access_token".to_string(),
                    self.credentials.access_token.clone(),
                ),
            ],
        );
        let value = self.send_json(Stage::Identity, request).await?;
        let id = self.required_string(&value, "id", Stage::Identity)?;
        let username = self.required_string(&value, "username", Stage::Identity)?;
        Ok(Identity { id, username })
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

fn optional_string(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(ToString::to_string)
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

/// The container's `status`, whatever shape the payload used.
///
/// Meta documents `status` on the Threads container; `status_code` is read as a
/// fallback so a payload that uses Instagram's spelling is still understood.
fn container_status(value: &Value) -> String {
    value
        .get("status")
        .and_then(Value::as_str)
        .or_else(|| value.get("status_code").and_then(Value::as_str))
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase()
}

/// Meta's own words for a failed container, if it gave any.
fn container_detail(value: &Value) -> String {
    value
        .get("error_message")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| "no error_message reported".to_string())
}

/// The id-based permalink fallback, mirroring Python's `_fetch_permalink`.
///
/// `https://www.threads.net/@{safe_handle(user_id)}/post/{media_id}`.
#[must_use]
pub fn fallback_permalink(user_id: &str, media_id: &str) -> String {
    format!(
        "https://www.threads.net/@{}/post/{media_id}",
        safe_handle(user_id)
    )
}

/// Best-effort slug for a Threads user ID (used only in fallback URLs).
///
/// Mirrors Python's `_safe_handle`: alphanumeric characters only, at most 30,
/// or `"user"` when nothing survives.
#[must_use]
pub fn safe_handle(user_id: &str) -> String {
    let slug: String = user_id
        .chars()
        .filter(|character| character.is_alphanumeric())
        .take(30)
        .collect();
    if slug.is_empty() {
        "user".to_string()
    } else {
        slug
    }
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
        assert_eq!(state(r#"{"status":"FINISHED"}"#), ContainerState::Finished);
        assert_eq!(
            state(r#"{"status":"PUBLISHED"}"#),
            ContainerState::Published
        );
        assert!(matches!(
            state(r#"{"status":"IN_PROGRESS"}"#),
            ContainerState::InProgress { .. }
        ));
        assert!(matches!(
            state(r#"{"status":"ERROR","error_message":"FAILED_DOWNLOADING_VIDEO"}"#),
            ContainerState::Error { .. }
        ));
        assert!(matches!(
            state(r#"{"status":"EXPIRED"}"#),
            ContainerState::Expired { .. }
        ));
        assert!(matches!(
            state(r#"{"status":"SOMETHING_NEW"}"#),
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
    fn the_poll_ladder_doubles_and_is_capped() {
        let policy = PollPolicy::default();
        assert_eq!(policy.first_delay_ms, 2_000);
        assert_eq!(policy.next_delay(2_000), 4_000);
        assert_eq!(policy.next_delay(4_000), 8_000);
        assert_eq!(policy.next_delay(32_000), 60_000);
        assert_eq!(policy.next_delay(60_000), 60_000);
    }

    #[test]
    fn the_fallback_permalink_mirrors_the_python_slug() {
        assert_eq!(
            fallback_permalink("17841400000000000", "media-1"),
            "https://www.threads.net/@17841400000000000/post/media-1"
        );
        assert_eq!(safe_handle("user-name_1"), "username1");
        assert_eq!(safe_handle("---"), "user");
        assert_eq!(safe_handle(&"a".repeat(40)).len(), 30);
    }
}
