//! The live HTTP transport: the crate's [`Transport`] seam over `reqwest`.
//!
//! The exchange is performed by an async [`HttpAdapter`] and this module does
//! only the mapping: query parameters onto the URL, form parameters into an
//! `application/x-www-form-urlencoded` body, a multipart upload into a
//! `multipart/form-data` body with a CSPRNG boundary, and the answer back into
//! an [`HttpResponse`].
//!
//! Three things are decided here rather than by the logic layer, and each one is
//! a place a caller could get wrong if it guessed:
//!
//! * **Percent-encoding.** [`HttpRequest`] carries parameters as pairs
//!   precisely so that this layer — not the publisher — decides how a caption
//!   containing `&` is escaped. A pre-encoded string could be encoded twice.
//! * **The multipart boundary.** The publisher states the intent
//!   (`multipart/form-data`, one binary part) and the transport is the only
//!   layer that can serialise it, so it is also the layer that appends
//!   `boundary=` to the `Content-Type`. The boundary is 16 bytes from the OS
//!   CSPRNG, regenerated if it happens to occur in the body.
//! * **No redirects, no retries, no credentials in a message.** Inherited from
//!   [`ClientConfig::for_destination`]. `access_token` is a query parameter or
//!   form field on the Graph API, so every error path has one in its URL and the
//!   redaction in [`xpst_provider::http::redact_text`] is what keeps it out of
//!   the report.
//!
//! The failure *kind* survives the mapping: a DNS or TLS failure is
//! [`TransportErrorKind::PreSend`] (nothing was delivered), a timeout is
//! [`TransportErrorKind::Timeout`], and a broken exchange is
//! [`TransportErrorKind::PostSendIo`]. The publisher needs that distinction to
//! decide whether a lost publish answer is a safe retry or an unconfirmed post.

use xpst_provider::http::{
    form_encode, query_encode, ClientConfig, HttpAdapter, HttpMethod, PreparedRequest,
    ReqwestAdapter,
};

use crate::transport::{
    HttpRequest, HttpResponse, Method, MultipartFile, Transport, TransportError, TransportErrorKind,
};

/// The Facebook Graph endpoints over a real HTTP client.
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
        // One call, one request. A Page post is not idempotent and has no
        // idempotency key, so a retry is a decision that needs the reconciliation
        // step — never something this layer does on its own.
        let prepared = prepare(request);
        let response = self.adapter.execute(prepared).await.map_err(|failure| {
            TransportError::new(
                TransportErrorKind::from_http_failure(failure.kind),
                failure.to_string(),
            )
        })?;
        let body = response.body_text();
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
        Method::Get => (HttpMethod::Get, Vec::new(), None),
        Method::Delete => (HttpMethod::Delete, Vec::new(), None),
        Method::PostForm => (
            HttpMethod::Post,
            form_encode(&request.form).into_bytes(),
            Some("application/x-www-form-urlencoded".to_string()),
        ),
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
        url: with_query(&request.url, &request.query),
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

/// Append `query` to `url`, keeping any query the URL already carries.
fn with_query(url: &str, query: &[(String, String)]) -> String {
    if query.is_empty() {
        return url.to_owned();
    }
    let encoded = query_encode(query);
    if url.contains('?') {
        if url.ends_with('?') || url.ends_with('&') {
            format!("{url}{encoded}")
        } else {
            format!("{url}&{encoded}")
        }
    } else {
        format!("{url}?{encoded}")
    }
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
    async fn a_get_merges_its_parameters_into_an_existing_query() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, b"{\"id\":\"1\"}".to_vec()))]);
        let transport = transport(adapter);
        let request = HttpRequest::get(
            "https://graph.facebook.com/v26.0/me/accounts?fields=id".to_owned(),
            vec![("access_token".to_owned(), "TOKEN/1".to_owned())],
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Get);
        assert_eq!(
            sent[0].url,
            "https://graph.facebook.com/v26.0/me/accounts?fields=id&access_token=TOKEN%2F1"
        );
        assert!(sent[0].body.is_empty());
        assert_eq!(sent[0].header("content-type"), None);
    }

    #[tokio::test]
    async fn a_form_post_encodes_every_parameter_and_states_its_type() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, b"{}".to_vec()))]);
        let transport = transport(adapter);
        let request = HttpRequest::post_form(
            "https://graph.facebook.com/v26.0/1/feed".to_owned(),
            vec![
                ("message".to_owned(), "a & b".to_owned()),
                ("access_token".to_owned(), "TOKEN".to_owned()),
            ],
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Post);
        assert_eq!(
            String::from_utf8_lossy(&sent[0].body),
            "message=a+%26+b&access_token=TOKEN"
        );
        assert_eq!(
            sent[0].header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(sent[0].url, "https://graph.facebook.com/v26.0/1/feed");
    }

    #[tokio::test]
    async fn a_multipart_post_states_a_boundary_its_body_actually_uses() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, b"{\"id\":\"v1\"}".to_vec()))]);
        let transport = transport(adapter);
        let request = HttpRequest::post_multipart(
            "https://graph-video.facebook.com/v26.0/1/videos".to_owned(),
            vec![
                ("description".to_owned(), "hello".to_owned()),
                ("access_token".to_owned(), "TOKEN".to_owned()),
            ],
            MultipartFile {
                field: "source".to_owned(),
                file_name: "clip.mp4".to_owned(),
                content_type: "video/mp4".to_owned(),
                bytes: b"not-a-real-video".to_vec(),
            },
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Post);
        let content_type = sent[0].header("content-type").expect("a content type");
        assert!(
            content_type.starts_with("multipart/form-data; boundary="),
            "{content_type}"
        );
        let boundary = content_type.split("boundary=").nth(1).expect("a boundary");
        let body = String::from_utf8_lossy(&sent[0].body);
        assert!(body.contains(&format!("--{boundary}\r\n")), "{body}");
        assert!(
            body.contains("name=\"description\"\r\n\r\nhello\r\n"),
            "{body}"
        );
        assert!(
            body.contains(
                "name=\"source\"; filename=\"clip.mp4\"\r\nContent-Type: video/mp4\r\n\r\n"
            ),
            "{body}"
        );
        assert!(body.contains("not-a-real-video"), "{body}");
        assert!(body.ends_with(&format!("--{boundary}--\r\n")), "{body}");
    }

    #[tokio::test]
    async fn a_delete_carries_its_query_and_no_body() {
        let adapter =
            RecordingAdapter::scripted(vec![Ok(reply(200, b"{\"success\":true}".to_vec()))]);
        let transport = transport(adapter);
        let request = HttpRequest::delete(
            "https://graph.facebook.com/v26.0/post-1".to_owned(),
            vec![("access_token".to_owned(), "TOKEN".to_owned())],
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Delete);
        assert_eq!(
            sent[0].url,
            "https://graph.facebook.com/v26.0/post-1?access_token=TOKEN"
        );
        assert!(sent[0].body.is_empty());
    }

    #[tokio::test]
    async fn the_response_body_is_decoded_as_text() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(
            400,
            br#"{"error":{"message":"Invalid parameter"}}"#.to_vec(),
        )
        .with_header("Content-Type", "application/json"))]);
        let transport = transport(adapter);

        let response = transport
            .send(&HttpRequest::get(
                "https://graph.facebook.com/v26.0/1".to_owned(),
                Vec::new(),
            ))
            .await
            .expect("a 400 is still a response");

        assert_eq!(response.status, 400);
        assert!(!response.is_success());
        assert_eq!(response.header("content-type"), Some("application/json"));
        assert_eq!(
            response.body,
            r#"{"error":{"message":"Invalid parameter"}}"#
        );
    }

    #[tokio::test]
    async fn an_access_token_in_the_url_never_reaches_the_error() {
        let adapter = RecordingAdapter::scripted(vec![Err(HttpFailure::new(
            HttpFailureKind::Connect,
            "connection refused sending https://graph.facebook.com/v26.0/1?access_token=SECRET-TOKEN",
        ))]);
        let transport = transport(adapter);
        let request = HttpRequest::get(
            "https://graph.facebook.com/v26.0/1".to_owned(),
            vec![("access_token".to_owned(), "SECRET-TOKEN".to_owned())],
        );

        let error = transport
            .send(&request)
            .await
            .expect_err("scripted failure");
        let rendered = error.to_string();

        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(rendered.contains("access_token=REDACTED"), "{rendered}");
    }

    /// The kind survives the mapping, which is what lets the publisher tell a
    /// safe retry from an unconfirmed post.
    #[tokio::test]
    async fn a_connect_failure_is_pre_send_and_a_timeout_is_not() {
        let connect = HttpTransport::new(RecordingAdapter::scripted(vec![Err(HttpFailure::new(
            HttpFailureKind::Connect,
            "dns failure",
        ))]));
        let error = connect
            .send(&HttpRequest::get(
                "https://graph.facebook.com/v26.0/1",
                Vec::new(),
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
            .send(&HttpRequest::get(
                "https://graph.facebook.com/v26.0/1",
                Vec::new(),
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
