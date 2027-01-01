//! The HTTP seam the Rumble partner-API call goes through.
//!
//! This crate owns Rumble's *logic* — which path to take, what to send, and
//! what an answer means. It deliberately owns no HTTP client: the engine
//! supplies one implementation of [`Transport`], and the tests supply a fake
//! that records requests and replays scripted responses. That is what keeps
//! `cargo test` free of network access and keeps the request shape reviewable
//! as data instead of hidden inside a client library.
//!
//! # Why the seam is async
//!
//! A long-form rendition is a multi-megabyte multipart body and the partner
//! endpoint answers only after it has read the whole thing. A blocking send
//! cannot be cancelled by `SIGINT`, a graceful `xpst serve` shutdown or a
//! `tokio::time::timeout`, and it pins a blocking-pool thread for the duration.
//! So [`Transport::send`] is async and the live transport is `reqwest`'s async
//! client. Nothing in this crate spawns a blocking task.
//!
//! # Why a transport failure has a kind
//!
//! "No answer came back" is two different facts. A DNS or TLS failure means the
//! request never left the process. A timeout or a broken connection *after* the
//! bytes were written means the request may have landed. Rumble's partner API
//! has no idempotency key, so the distinction is carried from the client that
//! knows it to the caller that must decide whether a retry is safe.

use std::fmt;

use xpst_provider::http::{redact_url, HttpFailureKind};

/// How a request body is carried.
///
/// The partner endpoint takes one `multipart/form-data` POST: the text fields
/// (`title`, `description`, `visibility`) plus the rendition as the `video`
/// part. That is the only shape this crate needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Text fields in [`HttpRequest::form`] plus one binary part in
    /// [`HttpRequest::file`], as `multipart/form-data`.
    PostMultipart,
}

impl Method {
    /// The wire spelling, for a message or a log line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PostMultipart => "POST",
        }
    }
}

/// One binary part of a multipart upload.
///
/// The partner endpoint takes the rendition as a `video` part with the file's
/// own name and `video/mp4`. The boundary is the transport's business: the
/// publisher states the intent and the transport serialises it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartFile {
    /// Name of the form field (`video`).
    pub field: String,
    /// Filename reported to the server.
    pub file_name: String,
    /// Content type of the part (`video/mp4`).
    pub content_type: String,
    /// The file's bytes.
    pub bytes: Vec<u8>,
}

/// One outgoing request, as data.
///
/// `Debug` is hand-written (`H-07`): the partner API takes the key as an
/// `Authorization: Bearer` header, so a derived `Debug` prints the operator's
/// key into any log line, panic message or test failure that formats a request.
/// The body is described by length for the same reason — a multipart upload's
/// body is the operator's video.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    /// Form-body parameters. For a multipart request these are the text parts.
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
    /// A multipart `POST`: text fields plus one binary part.
    pub fn post_multipart(
        url: impl Into<String>,
        form: Vec<(String, String)>,
        file: MultipartFile,
    ) -> Self {
        Self {
            method: Method::PostMultipart,
            url: url.into(),
            form,
            file: Some(file),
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

    /// Case-insensitive header lookup.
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
/// and for a non-idempotent upload the only honest answer is "unconfirmed".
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
    fn a_request_never_renders_its_key_or_its_body() {
        let mut request = HttpRequest::post_multipart(
            "https://rumble.com/-/api/v1/media",
            vec![
                ("title".to_owned(), "Episode".to_owned()),
                ("visibility".to_owned(), "public".to_owned()),
            ],
            MultipartFile {
                field: "video".to_owned(),
                file_name: "clip.mp4".to_owned(),
                content_type: "video/mp4".to_owned(),
                bytes: vec![0xde, 0xad, 0xbe],
            },
        );
        request
            .headers
            .push(("Authorization".to_owned(), "Bearer SECRET-KEY".to_owned()));
        let rendered = format!("{request:?}");
        assert!(!rendered.contains("SECRET-KEY"), "{rendered}");
        assert!(rendered.contains("Authorization=<redacted>"), "{rendered}");
        assert!(rendered.contains("title=Episode"), "{rendered}");
        assert!(
            rendered.contains("video: clip.mp4 (3 bytes, video/mp4)"),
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
    fn a_multipart_request_carries_its_fields_and_file() {
        let request = HttpRequest::post_multipart(
            "https://rumble.com/-/api/v1/media",
            vec![("title".to_owned(), "Episode".to_owned())],
            MultipartFile {
                field: "video".to_owned(),
                file_name: "clip.mp4".to_owned(),
                content_type: "video/mp4".to_owned(),
                bytes: vec![1, 2, 3],
            },
        );
        assert_eq!(request.method, Method::PostMultipart);
        assert_eq!(request.method.as_str(), "POST");
        assert_eq!(request.form_value("title"), Some("Episode"));
        assert_eq!(
            request.file.as_ref().map(|file| file.field.as_str()),
            Some("video")
        );
    }
}
