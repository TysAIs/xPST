//! The live HTTP transport: the crate's [`Transport`] seam over `reqwest`.
//!
//! The exchange is performed by an async [`HttpAdapter`] and this module does
//! only the mapping: the text fields and the rendition into a
//! `multipart/form-data` body with a CSPRNG boundary, and the answer back into
//! an [`HttpResponse`].
//!
//! Two things are decided here rather than by the logic layer, and each one is
//! a place a caller could get wrong if it guessed:
//!
//! * **The multipart boundary.** The publisher states the intent
//!   (`multipart/form-data`, one binary part) and the transport is the only
//!   layer that can serialise it, so it is also the layer that appends
//!   `boundary=` to the `Content-Type`. The boundary is 16 bytes from the OS
//!   CSPRNG, regenerated if it happens to occur in the body.
//! * **No redirects, no retries, no credentials in a message.** Inherited from
//!   [`ClientConfig::for_destination`]. The partner key is an `Authorization:
//!   Bearer` header, and the redaction in [`xpst_provider::http::redact_text`]
//!   is what keeps it out of the report.
//!
//! The failure *kind* survives the mapping: a DNS or TLS failure is
//! [`TransportErrorKind::PreSend`] (nothing was delivered), a timeout is
//! [`TransportErrorKind::Timeout`], and a broken exchange is
//! [`TransportErrorKind::PostSendIo`]. The publisher needs that distinction to
//! decide whether a lost upload answer is a safe retry or an unconfirmed post.

use xpst_provider::http::{ClientConfig, HttpAdapter, HttpMethod, PreparedRequest, ReqwestAdapter};

use crate::transport::{
    HttpRequest, HttpResponse, Method, MultipartFile, Transport, TransportError, TransportErrorKind,
};

/// The Rumble partner endpoint over a real HTTP client.
pub struct HttpTransport<A> {
    adapter: A,
}

impl<A> HttpTransport<A> {
    /// Wrap an adapter.
    pub fn new(adapter: A) -> Self {
        Self { adapter }
    }

    /// Borrow the adapter, so a test can read what was sent.
    pub fn adapter(&self) -> &A {
        &self.adapter
    }
}

impl HttpTransport<ReqwestAdapter> {
    /// The production transport.
    ///
    /// Async, because the publishing sequence is: a video upload is a
    /// multi-megabyte body and the exchange must not block the runtime.
    pub fn live() -> Result<Self, TransportError> {
        Self::live_with(&ClientConfig::for_destination())
    }

    /// The production transport with an adjusted policy.
    pub fn live_with(config: &ClientConfig) -> Result<Self, TransportError> {
        let adapter = ReqwestAdapter::new(config).map_err(|failure| {
            TransportError::new(
                TransportErrorKind::from_http_failure(failure.kind),
                failure.to_string(),
            )
        })?;
        Ok(Self::new(adapter))
    }
}

impl<A: HttpAdapter + Send + Sync> Transport for HttpTransport<A> {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        // One call, one request. The partner upload is not idempotent and has
        // no idempotency key, so a retry is a decision that needs the
        // reconciliation step — never something this layer does on its own.
        let prepared = prepare(request);
        let response = self.adapter.execute(prepared).await.map_err(|failure| {
            TransportError::new(
                TransportErrorKind::from_http_failure(failure.kind),
                failure.to_string(),
            )
        })?;
        let body = response.body_text();
        // Python's `HttpRumbleTransport.upload` returns
        // `payload if isinstance(payload, dict) else {"id": None, "raw": payload}`,
        // so a non-object 2xx body reaches the uploader wrapped. The wrapping
        // belongs to the transport, not the publisher: a fake transport that
        // returns a list is reported as that list.
        let body = match serde_json::from_str::<serde_json::Value>(&body) {
            Ok(serde_json::Value::Object(_)) => body,
            Ok(other) => {
                let mut map = serde_json::Map::new();
                map.insert("id".to_string(), serde_json::Value::Null);
                map.insert("raw".to_string(), other);
                serde_json::Value::Object(map).to_string()
            }
            Err(_) => body,
        };
        Ok(HttpResponse {
            status: response.status,
            headers: response.headers,
            body,
        })
    }
}

/// Materialise an [`HttpRequest`] into the exact bytes that go on the wire.
#[must_use]
pub fn prepare(request: &HttpRequest) -> PreparedRequest {
    let (method, body, content_type) = match request.method {
        Method::PostMultipart => {
            let boundary = boundary_for(request);
            let body = encode_multipart(&request.form, request.file.as_ref(), &boundary);
            (
                HttpMethod::Post,
                body,
                Some(format!("multipart/form-data; boundary={boundary}")),
            )
        }
    };
    let mut prepared = PreparedRequest {
        method,
        url: request.url.clone(),
        headers: request.headers.clone(),
        body,
    };
    if let Some(content_type) = content_type {
        if prepared.header("Content-Type").is_none() {
            prepared = prepared.with_header("Content-Type", content_type);
        }
    }
    prepared
}

/// A boundary unique to this request and absent from its bytes.
///
/// Sixteen bytes from the OS CSPRNG. If the generated boundary happens to occur
/// in the body — astronomically unlikely, but a truncated body is not a failure
/// worth risking — it is regenerated.
fn boundary_for(request: &HttpRequest) -> String {
    let mut haystack: Vec<u8> = Vec::new();
    for (name, value) in &request.form {
        haystack.extend_from_slice(name.as_bytes());
        haystack.extend_from_slice(value.as_bytes());
    }
    if let Some(file) = &request.file {
        haystack.extend_from_slice(&file.bytes);
    }
    for _ in 0..8 {
        let mut raw = [0u8; 16];
        if getrandom::fill(&mut raw).is_err() {
            return fallback_boundary();
        }
        let candidate = format!("xpst-{}", hex(&raw));
        if !contains(&haystack, candidate.as_bytes()) {
            return candidate;
        }
    }
    fallback_boundary()
}

/// A boundary from the clock and a counter, for the CSPRNG-unavailable path.
fn fallback_boundary() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("xpst-{nanos:032x}-{sequence:08x}")
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Whether `haystack` contains `needle`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Serialise one multipart body (RFC 7578).
///
/// The text fields come first, then the binary part, then the closing delimiter.
fn encode_multipart(
    fields: &[(String, String)],
    file: Option<&MultipartFile>,
    boundary: &str,
) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                quote(name)
            )
            .as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    if let Some(file) = file {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\n",
                quote(&file.field),
                quote(&file.file_name)
            )
            .as_bytes(),
        );
        body.extend_from_slice(
            format!(
                "Content-Type: {}\r\n\r\n",
                sanitised_content_type(&file.content_type)
            )
            .as_bytes(),
        );
        body.extend_from_slice(&file.bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// A part `Content-Type` that cannot break out of the header block.
///
/// The value is written straight into `Content-Type: {}\r\n\r\n`, so a `\r\n`
/// in it injects a header — or a whole second part. It is validated as
/// `type/subtype` with the RFC 7231 token alphabet, and anything else becomes
/// `application/octet-stream` rather than being passed through.
fn sanitised_content_type(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some((kind, subtype)) = trimmed.split_once('/') else {
        return "application/octet-stream".to_string();
    };
    if is_token(kind) && is_token(subtype) {
        trimmed.to_string()
    } else {
        "application/octet-stream".to_string()
    }
}

/// Whether a string is an RFC 7231 token (no separators, no controls).
fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(
                    character,
                    '!' | '#'
                        | '$'
                        | '%'
                        | '&'
                        | '\''
                        | '*'
                        | '+'
                        | '-'
                        | '.'
                        | '^'
                        | '_'
                        | '`'
                        | '|'
                        | '~'
                )
        })
}

/// Quote a header parameter value, dropping the characters that could break out
/// of it. A media filename is attacker-adjacent input in the sense that it comes
/// from the user's filesystem.
fn quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '\r' | '\n' | '\0' => quoted.push(' '),
            other => quoted.push(other),
        }
    }
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;
    use xpst_provider::http::fake::{reply, RecordingAdapter};
    use xpst_provider::http::{HttpFailure, HttpFailureKind};

    fn transport(adapter: RecordingAdapter) -> HttpTransport<RecordingAdapter> {
        HttpTransport::new(adapter)
    }

    #[tokio::test]
    async fn a_multipart_post_states_a_boundary_its_body_actually_uses() {
        let adapter =
            RecordingAdapter::scripted(vec![Ok(reply(200, b"{\"id\":\"abc123\"}".to_vec()))]);
        let transport = transport(adapter);
        let mut request = HttpRequest::post_multipart(
            "https://rumble.com/-/api/v1/media".to_owned(),
            vec![
                ("title".to_owned(), "Episode".to_owned()),
                ("description".to_owned(), "hello".to_owned()),
                ("visibility".to_owned(), "public".to_owned()),
            ],
            MultipartFile {
                field: "video".to_owned(),
                file_name: "clip.mp4".to_owned(),
                content_type: "video/mp4".to_owned(),
                bytes: b"not-a-real-video".to_vec(),
            },
        );
        request
            .headers
            .push(("Authorization".to_owned(), "Bearer TOKEN".to_owned()));

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Post);
        assert_eq!(sent[0].url, "https://rumble.com/-/api/v1/media");
        assert_eq!(sent[0].header("authorization"), Some("Bearer TOKEN"));
        let content_type = sent[0].header("content-type").expect("a content type");
        assert!(
            content_type.starts_with("multipart/form-data; boundary="),
            "{content_type}"
        );
        let boundary = content_type.split("boundary=").nth(1).expect("a boundary");
        let body = String::from_utf8_lossy(&sent[0].body);
        assert!(body.contains(&format!("--{boundary}\r\n")), "{body}");
        assert!(body.contains("name=\"title\"\r\n\r\nEpisode\r\n"), "{body}");
        assert!(
            body.contains("name=\"description\"\r\n\r\nhello\r\n"),
            "{body}"
        );
        assert!(
            body.contains("name=\"visibility\"\r\n\r\npublic\r\n"),
            "{body}"
        );
        assert!(
            body.contains(
                "name=\"video\"; filename=\"clip.mp4\"\r\nContent-Type: video/mp4\r\n\r\n"
            ),
            "{body}"
        );
        assert!(body.contains("not-a-real-video"), "{body}");
        assert!(body.ends_with(&format!("--{boundary}--\r\n")), "{body}");
    }

    #[tokio::test]
    async fn the_response_body_is_decoded_as_text() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(
            403,
            br#"{"error":"partner only"}"#.to_vec(),
        )
        .with_header("Content-Type", "application/json"))]);
        let transport = transport(adapter);

        let response = transport
            .send(&HttpRequest::post_multipart(
                "https://rumble.com/-/api/v1/media".to_owned(),
                Vec::new(),
                MultipartFile {
                    field: "video".to_owned(),
                    file_name: "clip.mp4".to_owned(),
                    content_type: "video/mp4".to_owned(),
                    bytes: Vec::new(),
                },
            ))
            .await
            .expect("a 403 is still a response");

        assert_eq!(response.status, 403);
        assert!(!response.is_success());
        assert_eq!(response.header("content-type"), Some("application/json"));
        assert_eq!(response.body, r#"{"error":"partner only"}"#);
    }

    #[tokio::test]
    async fn a_key_in_a_failure_message_never_reaches_the_error() {
        let adapter = RecordingAdapter::scripted(vec![Err(HttpFailure::new(
            HttpFailureKind::Connect,
            "connection refused sending https://rumble.com/-/api/v1/media with Bearer SECRET-KEY",
        ))]);
        let transport = transport(adapter);
        let request = HttpRequest::post_multipart(
            "https://rumble.com/-/api/v1/media".to_owned(),
            Vec::new(),
            MultipartFile {
                field: "video".to_owned(),
                file_name: "clip.mp4".to_owned(),
                content_type: "video/mp4".to_owned(),
                bytes: Vec::new(),
            },
        );

        let error = transport
            .send(&request)
            .await
            .expect_err("scripted failure");
        let rendered = error.to_string();

        assert!(!rendered.contains("SECRET-KEY"), "{rendered}");
        assert!(rendered.contains("Bearer REDACTED"), "{rendered}");
    }

    /// The kind survives the mapping, which is what lets the publisher tell a
    /// safe retry from an unconfirmed upload.
    #[tokio::test]
    async fn a_connect_failure_is_pre_send_and_a_timeout_is_not() {
        let connect = HttpTransport::new(RecordingAdapter::scripted(vec![Err(HttpFailure::new(
            HttpFailureKind::Connect,
            "dns failure",
        ))]));
        let error = connect
            .send(&HttpRequest::post_multipart(
                "https://rumble.com/-/api/v1/media".to_owned(),
                Vec::new(),
                MultipartFile {
                    field: "video".to_owned(),
                    file_name: "clip.mp4".to_owned(),
                    content_type: "video/mp4".to_owned(),
                    bytes: Vec::new(),
                },
            ))
            .await
            .expect_err("scripted failure");
        assert_eq!(error.kind, TransportErrorKind::PreSend);
        assert!(error.is_pre_send());

        let timeout = HttpTransport::new(RecordingAdapter::scripted(vec![Err(HttpFailure::new(
            HttpFailureKind::Timeout,
            "no answer",
        ))]));
        let error = timeout
            .send(&HttpRequest::post_multipart(
                "https://rumble.com/-/api/v1/media".to_owned(),
                Vec::new(),
                MultipartFile {
                    field: "video".to_owned(),
                    file_name: "clip.mp4".to_owned(),
                    content_type: "video/mp4".to_owned(),
                    bytes: Vec::new(),
                },
            ))
            .await
            .expect_err("scripted failure");
        assert_eq!(error.kind, TransportErrorKind::Timeout);
        assert!(!error.is_pre_send());
    }

    #[test]
    fn a_part_content_type_cannot_inject_a_header() {
        assert_eq!(sanitised_content_type("video/mp4"), "video/mp4");
        assert_eq!(
            sanitised_content_type("video/mp4\r\nX-Evil: 1"),
            "application/octet-stream"
        );
        assert_eq!(
            sanitised_content_type("nonsense"),
            "application/octet-stream"
        );
    }

    #[test]
    fn a_filename_cannot_break_out_of_its_quoted_parameter() {
        assert_eq!(quote("clip.mp4"), "clip.mp4");
        assert_eq!(quote("a\"b\\c"), "a\\\"b\\\\c");
        assert_eq!(quote("a\r\nb"), "a  b");
    }
}
