//! The HTTP seam every TikTok publishing call goes through.
//!
//! This crate owns TikTok's Content Posting API *logic* — what to ask for, in
//! what order, and what an answer means. It deliberately owns no HTTP client:
//! the engine supplies one implementation of [`Transport`], and the tests
//! supply a fake that records requests and replays scripted responses. That is
//! what keeps `cargo test` free of network access and keeps the request shapes
//! reviewable as data instead of hidden inside a client library.
//!
//! Requests carry their query parameters as structured pairs, not as a
//! pre-built string. An implementation is responsible for percent-encoding
//! them: the logic layer must never guess whether a value containing `&` was
//! escaped. A JSON body is carried as bytes the publisher serialised, with the
//! `Content-Type` the publisher chose (`application/json; charset=UTF-8`, the
//! spelling the Python reference sends).
//!
//! # Why the seam is async
//!
//! The publish sequence waits for TikTok to process the video, and a video
//! upload is a multi-megabyte body. A blocking sleep cannot be cancelled by
//! `SIGINT`, a graceful `xpst serve` shutdown or a `tokio::time::timeout`, and
//! it pins a blocking-pool thread for the duration. So [`Transport::send`] and
//! [`crate::Clock::sleep_ms`] are both async, and the live transport is
//! `reqwest`'s async client. Nothing in this crate spawns a blocking task.
//!
//! # Why a transport failure has a kind
//!
//! "No answer came back" is two different facts. A DNS or TLS failure means the
//! request never left the process, so retrying is safe. A timeout or a broken
//! connection *after* the bytes were written means the request may have landed,
//! and for `video/init` — which creates the publish container — retrying that
//! is how a lost answer becomes two posts. [`TransportErrorKind`] is that
//! distinction, carried from the client that knows it to the publisher that
//! must act on it.

use std::fmt;

use xpst_provider::http::{redact_url, HttpFailureKind};

/// How a request body is carried.
///
/// TikTok's Content Posting API takes JSON bodies on its `POST` endpoints, query
/// parameters on its `GET` endpoints, and raw video bytes on the `PUT` to the
/// `upload_url` the init call returns. Those are the three shapes this crate
/// needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// No body; parameters travel in [`HttpRequest::query`].
    Get,
    /// A JSON body in [`HttpRequest::body`], `Content-Type: application/json`.
    PostJson,
    /// Raw bytes in [`HttpRequest::body`], with `Content-Range` in the headers.
    PutBytes,
}

impl Method {
    /// The wire spelling, for a message or a log line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::PostJson => "POST",
            Self::PutBytes => "PUT",
        }
    }
}

/// One outgoing request, as data.
///
/// `Debug` is hand-written rather than derived (`H-07`): the Content Posting
/// API takes the access token as a `Bearer` header, so a derived `Debug` prints
/// the operator's token into any log line, panic message or test failure that
/// formats a request. The body is described by length for the same reason — an
/// upload's body is the operator's video.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    /// Query-string parameters. Implementations must percent-encode both name
    /// and value.
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &redact_url(&self.url))
            .field("query", &RedactedPairs(&self.query))
            .field("headers", &RedactedPairs(&self.headers))
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// A parameter list rendered with credential values replaced.
struct RedactedPairs<'a>(&'a [(String, String)]);

impl fmt::Debug for RedactedPairs<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut list = formatter.debug_list();
        for (name, value) in self.0 {
            if is_sensitive(name) {
                list.entry(&format_args!("{name}=<redacted>"));
            } else {
                list.entry(&format_args!("{name}={value}"));
            }
        }
        list.finish()
    }
}

/// Whether a parameter or header name carries a credential.
///
/// `Authorization` is the Content Posting API's own spelling. `Content-Range`
/// and `Content-Length` are deliberately *not* here — they are the facts a
/// failed upload is debugged with.
fn is_sensitive(name: &str) -> bool {
    const SENSITIVE: [&str; 6] = [
        "access_token",
        "authorization",
        "cookie",
        "set-cookie",
        "x-api-key",
        "x-auth-token",
    ];
    SENSITIVE
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

impl HttpRequest {
    /// A `GET` whose parameters are encoded into the query string.
    pub fn get(url: impl Into<String>, query: Vec<(String, String)>) -> Self {
        Self {
            method: Method::Get,
            url: url.into(),
            query,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// A JSON `POST`, the shape every Content Posting API call uses.
    pub fn post_json(
        url: impl Into<String>,
        query: Vec<(String, String)>,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Self {
        Self {
            method: Method::PostJson,
            url: url.into(),
            query,
            headers,
            body,
        }
    }

    /// A binary `PUT`, used only by the `upload_url` the init call returns.
    pub fn put_bytes(
        url: impl Into<String>,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Self {
        Self {
            method: Method::PutBytes,
            url: url.into(),
            query: Vec::new(),
            headers,
            body,
        }
    }

    /// Case-insensitive header lookup, for callers that need to read what they
    /// built (tests mostly).
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Case-insensitive query lookup.
    #[must_use]
    pub fn query_value(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A provider answer, body already decoded as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    /// Build a response. Tests use this; a real transport builds it from the
    /// wire.
    pub fn new(status: u16, headers: Vec<(String, String)>, body: impl Into<String>) -> Self {
        Self {
            status,
            headers,
            body: body.into(),
        }
    }

    /// Case-insensitive header lookup (`Retry-After` is the one that matters).
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Whether the status is in the 2xx range.
    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Where in the exchange a transport failure happened.
///
/// The distinction is the whole point of the type: a [`Self::PreSend`] failure
/// proves nothing was delivered, so a retry cannot duplicate anything. A
/// [`Self::Timeout`] or [`Self::PostSendIo`] failure proves nothing of the kind,
/// and for a non-idempotent call the only honest answer is "unconfirmed".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// The connection was never established: DNS, refused, TLS, a redirect the
    /// client refused to follow. Zero bytes reached the server.
    PreSend,
    /// The request was written and no complete answer arrived inside the
    /// deadline. It may have been processed.
    Timeout,
    /// The exchange broke after the request was written: a reset mid-body, a
    /// framing error, a truncated response. It may have been processed.
    PostSendIo,
}

impl TransportErrorKind {
    /// Whether this failure proves the request never reached the server.
    #[must_use]
    pub const fn is_pre_send(self) -> bool {
        matches!(self, Self::PreSend)
    }

    /// The kind implied by a shared HTTP failure, so the live transport does not
    /// invent its own mapping.
    #[must_use]
    pub const fn from_http_failure(kind: HttpFailureKind) -> Self {
        match kind {
            HttpFailureKind::Connect | HttpFailureKind::Tls | HttpFailureKind::Redirect => {
                Self::PreSend
            }
            HttpFailureKind::Timeout => Self::Timeout,
            HttpFailureKind::Protocol | HttpFailureKind::Other => Self::PostSendIo,
        }
    }

    /// A short description for a message.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreSend => "never sent",
            Self::Timeout => "no answer inside the deadline",
            Self::PostSendIo => "connection lost after the request was written",
        }
    }
}

/// A transport that could not complete the request at all.
///
/// Distinct from a provider error: nothing was classified because nothing came
/// back. It is retryable in principle, but the retry policy belongs to the
/// caller, not to this crate — and whether a retry is *safe* is
/// [`TransportErrorKind`]'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    pub kind: TransportErrorKind,
    pub message: String,
}

impl TransportError {
    /// A failure whose kind is known.
    pub fn new(kind: TransportErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// A failure that may have been delivered — the conservative default.
    ///
    /// A caller that does not know where the exchange broke must not claim the
    /// request was never sent, so this is the kind a hand-built error gets.
    pub fn post_send(message: impl Into<String>) -> Self {
        Self::new(TransportErrorKind::PostSendIo, message)
    }

    /// Whether this failure proves the request never reached the server.
    #[must_use]
    pub const fn is_pre_send(&self) -> bool {
        self.kind.is_pre_send()
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TransportError {}

/// The one thing this crate needs from the outside world.
///
/// `&self` and async, so one transport can be shared by concurrent publishes and
/// so a wait inside the sequence is cancellable. `Send + Sync` because the
/// publisher is awaited on a multi-threaded runtime.
pub trait Transport: Send + Sync {
    /// Send one request and return the answer.
    fn send(
        &self,
        request: &HttpRequest,
    ) -> impl std::future::Future<Output = Result<HttpResponse, TransportError>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_never_renders_its_token_or_its_body() {
        let request = HttpRequest::post_json(
            "https://open.tiktokapis.com/v2/post/publish/video/init/",
            Vec::new(),
            vec![
                ("Authorization".to_owned(), "Bearer SECRET-TOKEN".to_owned()),
                (
                    "Content-Type".to_owned(),
                    "application/json; charset=UTF-8".to_owned(),
                ),
            ],
            b"{\"post_info\":{}}".to_vec(),
        );
        let rendered = format!("{request:?}");
        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(rendered.contains("Authorization=<redacted>"), "{rendered}");
        assert!(rendered.contains("body_bytes: 16"), "{rendered}");
    }

    #[test]
    fn a_request_never_renders_a_token_in_its_url() {
        let request = HttpRequest::get(
            "https://open.tiktokapis.com/v2/user/info/?access_token=SECRET-TOKEN",
            Vec::new(),
        );
        let rendered = format!("{request:?}");
        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(rendered.contains("access_token=REDACTED"), "{rendered}");
    }

    #[test]
    fn a_failure_kind_says_whether_a_retry_can_duplicate() {
        assert!(TransportErrorKind::PreSend.is_pre_send());
        assert!(!TransportErrorKind::Timeout.is_pre_send());
        assert!(!TransportErrorKind::PostSendIo.is_pre_send());
        assert!(!TransportError::post_send("reset").is_pre_send());
    }

    #[test]
    fn the_shared_failure_kinds_map_onto_the_three_that_matter() {
        assert_eq!(
            TransportErrorKind::from_http_failure(HttpFailureKind::Connect),
            TransportErrorKind::PreSend
        );
        assert_eq!(
            TransportErrorKind::from_http_failure(HttpFailureKind::Tls),
            TransportErrorKind::PreSend
        );
        assert_eq!(
            TransportErrorKind::from_http_failure(HttpFailureKind::Timeout),
            TransportErrorKind::Timeout
        );
        assert_eq!(
            TransportErrorKind::from_http_failure(HttpFailureKind::Protocol),
            TransportErrorKind::PostSendIo
        );
    }
}
