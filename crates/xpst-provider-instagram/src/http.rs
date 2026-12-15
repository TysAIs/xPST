//! The live HTTP transport: the crate's [`Transport`] seam over `reqwest`.
//!
//! The exchange is performed by an async [`HttpAdapter`] and this module does
//! only the mapping: query parameters onto the URL, form parameters into an
//! `application/x-www-form-urlencoded` body, raw bytes onto the resumable upload
//! endpoint, and the answer back into an [`HttpResponse`].
//!
//! Three things are decided here rather than by the logic layer, and each one is
//! a place a caller could get wrong if it guessed:
//!
//! * **Percent-encoding.** [`HttpRequest`] carries parameters as pairs
//!   precisely so that this layer — not the publisher — decides how a caption
//!   containing `&` is escaped. A pre-encoded string could be encoded twice.
//! * **Query merging.** The status endpoint is a bare `…/{container_id}` and the
//!   request adds `fields` and `access_token` to it. Appending blindly would
//!   produce a second `?`, which Meta reads as part of the first parameter's
//!   value.
//! * **No redirects, no retries, no credentials in a message.** Inherited from
//!   [`ClientConfig::for_destination`]. `access_token` is a query parameter on
//!   the Graph API, so every error path has one in its URL and the redaction in
//!   [`xpst_provider::http::redact_text`] is what keeps it out of the report.
//!
//! The failure *kind* survives the mapping: a DNS or TLS failure is
//! [`TransportErrorKind::PreSend`] (nothing was delivered), a timeout is
//! [`TransportErrorKind::Timeout`], and a broken exchange is
//! [`TransportErrorKind::PostSendIo`]. The publisher needs that distinction to
//! decide whether a lost `media_publish` answer is a safe retry or an
//! unconfirmed post.

use xpst_provider::http::{
    form_encode, query_encode, ClientConfig, HttpAdapter, HttpMethod, PreparedRequest,
    ReqwestAdapter,
};

use crate::transport::{
    HttpRequest, HttpResponse, Method, Transport, TransportError, TransportErrorKind,
};

/// The Graph API and resumable upload endpoints over a real HTTP client.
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
    /// Async, because the publishing sequence is: the container poll is a
    /// cancellable `tokio::time::sleep`, so the exchange that precedes it must
    /// not block the runtime.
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
        // One call, one request. `media_publish` is not idempotent and has no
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
        Method::PostForm => (
            HttpMethod::Post,
            form_encode(&request.form).into_bytes(),
            Some("application/x-www-form-urlencoded"),
        ),
        Method::PostBytes => (HttpMethod::Post, request.body.clone(), None),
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
///
/// The status endpoint is a bare `…/{container_id}`; `fields` and `access_token`
/// are added on top of it. Joining with the wrong separator would make Meta read
/// `status_code?access_token` as one value.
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
            "https://graph.facebook.com/v26.0/17841400/media?fields=status_code".to_owned(),
            vec![("access_token".to_owned(), "TOKEN/1".to_owned())],
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Get);
        assert_eq!(
            sent[0].url,
            "https://graph.facebook.com/v26.0/17841400/media?fields=status_code&access_token=TOKEN%2F1"
        );
        assert!(sent[0].body.is_empty());
        assert_eq!(sent[0].header("content-type"), None);
    }

    #[tokio::test]
    async fn a_get_without_parameters_leaves_the_url_alone() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, b"{}".to_vec()))]);
        let transport = transport(adapter);
        transport
            .send(&HttpRequest::get(
                "https://graph.example/1".to_owned(),
                Vec::new(),
            ))
            .await
            .expect("the script answered");
        assert_eq!(
            transport.adapter().requests()[0].url,
            "https://graph.example/1"
        );
    }

    #[tokio::test]
    async fn a_form_post_encodes_every_parameter_and_states_its_type() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, b"{}".to_vec()))]);
        let transport = transport(adapter);
        let request = HttpRequest::post_form(
            "https://graph.facebook.com/v26.0/17841400/media".to_owned(),
            vec![
                ("caption".to_owned(), "a & b".to_owned()),
                ("access_token".to_owned(), "TOKEN".to_owned()),
            ],
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Post);
        assert_eq!(
            String::from_utf8_lossy(&sent[0].body),
            "caption=a+%26+b&access_token=TOKEN"
        );
        assert_eq!(
            sent[0].header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        // The URL is not the carrier for a form post.
        assert_eq!(
            sent[0].url,
            "https://graph.facebook.com/v26.0/17841400/media"
        );
    }

    #[tokio::test]
    async fn a_binary_upload_keeps_its_headers_and_its_bytes() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, b"{}".to_vec()))]);
        let transport = transport(adapter);
        let request = HttpRequest::post_bytes(
            "https://rupload.facebook.com/ig-api-upload/v26.0/1".to_owned(),
            vec![
                ("Authorization".to_owned(), "OAuth SECRET-TOKEN".to_owned()),
                ("offset".to_owned(), "0".to_owned()),
                ("file_size".to_owned(), "3".to_owned()),
            ],
            vec![0xde, 0xad, 0xbe],
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Post);
        assert_eq!(sent[0].header("authorization"), Some("OAuth SECRET-TOKEN"));
        assert_eq!(sent[0].header("offset"), Some("0"));
        assert_eq!(sent[0].body, vec![0xde, 0xad, 0xbe]);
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
                "https://graph.example/1".to_owned(),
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
            "connection refused sending https://graph.facebook.com/v26.0/1/media?access_token=SECRET-TOKEN",
        ))]);
        let transport = transport(adapter);
        let request = HttpRequest::get(
            "https://graph.example/1".to_owned(),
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

    #[tokio::test]
    async fn an_authorization_header_is_not_rendered_by_an_error_either() {
        let adapter = RecordingAdapter::scripted(vec![Err(HttpFailure::new(
            HttpFailureKind::Timeout,
            "no answer inside 300 s",
        ))]);
        let transport = transport(adapter);
        let request = HttpRequest::post_bytes(
            "https://rupload.facebook.com/ig-api-upload/v26.0/1".to_owned(),
            vec![("Authorization".to_owned(), "OAuth SECRET-TOKEN".to_owned())],
            vec![1, 2, 3],
        );

        let error = transport
            .send(&request)
            .await
            .expect_err("scripted failure");
        assert!(!error.to_string().contains("SECRET-TOKEN"), "{error}");
        assert!(!format!("{error:?}").contains("SECRET-TOKEN"));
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
            .send(&HttpRequest::get("https://graph.example/1", Vec::new()))
            .await
            .expect_err("scripted failure");
        assert_eq!(error.kind, TransportErrorKind::PreSend);
        assert!(error.is_pre_send());

        let timeout = HttpTransport::new(RecordingAdapter::scripted(vec![Err(HttpFailure::new(
            HttpFailureKind::Timeout,
            "no answer",
        ))]));
        let error = timeout
            .send(&HttpRequest::get("https://graph.example/1", Vec::new()))
            .await
            .expect_err("scripted failure");
        assert_eq!(error.kind, TransportErrorKind::Timeout);
        assert!(!error.is_pre_send());
    }
}
