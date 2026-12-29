//! The HTTP seam every Facebook Page call goes through.
//!
//! This crate owns the Page-scoped Graph API *logic* — what to ask for, in what
//! order, and what an answer means. It deliberately owns no HTTP client: the
//! engine supplies one implementation of [`Transport`], and the tests supply a
//! fake that records requests and replays scripted responses. That is what
//! keeps `cargo test` free of network access and keeps the request shapes
//! reviewable as data instead of hidden inside a client library.
//!
//! Requests carry their parameters as structured pairs, not as a pre-built
//! string. An implementation is responsible for percent-encoding them: the
//! logic layer must never guess whether a caption containing `&` was escaped.
//!
//! # Why the seam is async
//!
//! A video upload is a multi-megabyte multipart body and the Graph API answers
//! only after it has read the whole thing. A blocking send cannot be cancelled
//! by `SIGINT`, a graceful `xpst serve` shutdown or a `tokio::time::timeout`,
//! and it pins a blocking-pool thread for the duration. So [`Transport::send`]
//! is async and the live transport is `reqwest`'s async client. Nothing in this
//! crate spawns a blocking task.
//!
//! # Why a transport failure has a kind
//!
//! "No answer came back" is two different facts. A DNS or TLS failure means the
//! request never left the process, so retrying is safe. A timeout or a broken
//! connection *after* the bytes were written means the request may have landed,
//! and a Page post has no idempotency key — retrying that is how a lost answer
//! becomes two posts. [`TransportErrorKind`] is that distinction, carried from
//! the client that knows it to the publisher that must act on it.

use std::fmt;

use xpst_provider::http::{redact_url, HttpFailureKind};

/// How a request body is carried.
///
/// The Graph API takes publishing parameters as form fields on a `POST`, as
/// query parameters on a `GET`/`DELETE`, and as a `multipart/form-data` body
/// when a local file is uploaded (`source`). Those are the four shapes this
/// crate needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// No body; parameters travel in [`HttpRequest::query`].
    Get,
    /// Parameters travel in [`HttpRequest::form`] as
    /// `application/x-www-form-urlencoded`.
    PostForm,
    /// Text fields in [`HttpRequest::form`] plus one binary part in
    /// [`HttpRequest::file`], as `multipart/form-data`.
    PostMultipart,
    /// No body; parameters travel in [`HttpRequest::query`].
    Delete,
}

impl Method {
    /// The wire spelling, for a message or a log line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::PostForm => "POST",
            Self::PostMultipart => "POST",
            Self::Delete => "DELETE",
        }
    }
}

/// One binary part of a multipart upload.
///
/// The Graph API's video and photo endpoints take the file as a `source` part
/// with the file's own name and a content type. The boundary is the transport's
/// business: the publisher states the intent and the transport serialises it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartFile {
    /// Name of the form field (`source`).
    pub field: String,
    /// Filename reported to the server.
    pub file_name: String,
    /// Content type of the part (`video/mp4`, `application/octet-stream`).
    pub content_type: String,
    /// The file's bytes.
    pub bytes: Vec<u8>,
}

/// One outgoing request, as data.
///
/// `Debug` is hand-written rather than derived (`H-07`): the Graph API takes the
/// access token as a *query parameter* or a form field, so a derived `Debug`
/// prints the operator's token into any log line, panic message or test failure
/// that formats a request. The body is described by length for the same reason —
/// a multipart upload's body is the operator's video.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    /// Query-string parameters. Implementations must percent-encode both name
    /// and value.
    pub query: Vec<(String, String)>,
    /// Form-body parameters, same encoding rule. For a multipart request these
    /// are the text parts.
    pub form: Vec<(String, String)>,
    /// The binary part of a multipart request, when there is one.
    pub file: Option<MultipartFile>,
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &redact_url(&self.url))
            .field("query", &RedactedPairs(&self.query))
            .field("form", &RedactedPairs(&self.form))
            .field("headers", &RedactedPairs(&self.headers))
            .field(
                "file",
                &self.file.as_ref().map(|file| {
                    format!(
                        "{}: {} ({} bytes, {})",
                        file.field,
                        file.file_name,
                        file.bytes.len(),
                        file.content_type
                    )
                }),
            )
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
            form: Vec::new(),
            file: None,
            headers: Vec::new(),
        }
    }

    /// A form-encoded `POST`, the shape the Graph API's URL and text calls use.
    pub fn post_form(url: impl Into<String>, form: Vec<(String, String)>) -> Self {
        Self {
            method: Method::PostForm,
            url: url.into(),
            query: Vec::new(),
            form,
            file: None,
            headers: Vec::new(),
        }
    }

    /// A multipart `POST`: text fields plus one binary part.
    pub fn post_multipart(
        url: impl Into<String>,
        form: Vec<(String, String)>,
        file: MultipartFile,
    ) -> Self {
        Self {
            method: Method::PostMultipart,
            url: url.into(),
            query: Vec::new(),
            form,
            file: Some(file),
            headers: Vec::new(),
        }
    }

    /// A `DELETE` whose parameters are encoded into the query string.
    pub fn delete(url: impl Into<String>, query: Vec<(String, String)>) -> Self {
        Self {
            method: Method::Delete,
            url: url.into(),
            query,
            form: Vec::new(),
            file: None,
            headers: Vec::new(),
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

    /// Case-insensitive form lookup.
    #[must_use]
    pub fn form_value(&self, name: &str) -> Option<&str> {
        self.form
            .iter()
            .find(|(key, _)| key == name)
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
        let request = HttpRequest::post_form(
            "https://graph.facebook.com/v26.0/1/feed",
            vec![
                ("message".to_owned(), "hello".to_owned()),
                ("access_token".to_owned(), "SECRET-TOKEN".to_owned()),
            ],
        );
        let rendered = format!("{request:?}");
        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(rendered.contains("access_token=<redacted>"), "{rendered}");
        assert!(rendered.contains("message=hello"), "{rendered}");
    }

    #[test]
    fn a_request_never_renders_a_token_in_its_url() {
        let request = HttpRequest::get(
            "https://graph.facebook.com/v26.0/1?access_token=SECRET-TOKEN",
            Vec::new(),
        );
        let rendered = format!("{request:?}");
        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(rendered.contains("access_token=REDACTED"), "{rendered}");
    }

    #[test]
    fn a_multipart_request_describes_its_file_by_length_not_content() {
        let request = HttpRequest::post_multipart(
            "https://graph-video.facebook.com/v26.0/1/videos",
            vec![("access_token".to_owned(), "SECRET-TOKEN".to_owned())],
            MultipartFile {
                field: "source".to_owned(),
                file_name: "clip.mp4".to_owned(),
                content_type: "video/mp4".to_owned(),
                bytes: vec![0xde, 0xad, 0xbe],
            },
        );
        let rendered = format!("{request:?}");
        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(
            rendered.contains("source: clip.mp4 (3 bytes, video/mp4)"),
            "{rendered}"
        );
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

    #[test]
    fn a_delete_request_carries_its_query_and_no_body() {
        let request = HttpRequest::delete(
            "https://graph.facebook.com/v26.0/post-1",
            vec![("access_token".to_owned(), "TOKEN".to_owned())],
        );
        assert_eq!(request.method, Method::Delete);
        assert_eq!(request.method.as_str(), "DELETE");
        assert_eq!(request.query_value("access_token"), Some("TOKEN"));
        assert!(request.form.is_empty());
        assert!(request.file.is_none());
    }
}
