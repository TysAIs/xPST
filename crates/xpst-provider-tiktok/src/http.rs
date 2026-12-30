//! The live HTTP transport: the crate's [`Transport`] seam over `reqwest`.
//!
//! The exchange is performed by an async [`HttpAdapter`] and this module does
//! only the mapping: query parameters onto the URL, a JSON body with its
//! `Content-Type`, raw bytes onto the `upload_url`, and the answer back into an
//! [`HttpResponse`].
//!
//! Three things are decided here rather than by the logic layer, and each one is
//! a place a caller could get wrong if it guessed:
//!
//! * **Percent-encoding.** [`HttpRequest`] carries query parameters as pairs
//!   precisely so that this layer — not the publisher — decides how a value
//!   containing `&` is escaped. A pre-encoded string could be encoded twice.
//! * **Query merging.** The `user/info` endpoint is a bare `…/user/info/` and
//!   the request adds `fields` to it. Appending blindly would produce a second
//!   `?`, which TikTok reads as part of the first parameter's value.
//! * **No redirects, no retries, no credentials in a message.** Inherited from
//!   [`ClientConfig::for_destination`]. The access token is a `Bearer` header,
//!   and the redaction in [`xpst_provider::http::redact_text`] is what keeps it
//!   out of any error report.
//!
//! The failure *kind* survives the mapping: a DNS or TLS failure is
//! [`TransportErrorKind::PreSend`] (nothing was delivered), a timeout is
//! [`TransportErrorKind::Timeout`], and a broken exchange is
//! [`TransportErrorKind::PostSendIo`]. The publisher needs that distinction to
//! decide whether a lost upload answer is a safe retry or an unconfirmed post.

use xpst_provider::http::{
    query_encode, ClientConfig, HttpAdapter, HttpMethod, PreparedRequest, ReqwestAdapter,
};

use crate::transport::{
    HttpRequest, HttpResponse, Method, Transport, TransportError, TransportErrorKind,
};

/// The Content Posting API endpoints over a real HTTP client.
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
    /// Async, because the publishing sequence is: the status poll is a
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
        // One call, one request. `video/init` is not idempotent and has no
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
    let method = match request.method {
        Method::Get => HttpMethod::Get,
        Method::PostJson => HttpMethod::Post,
        Method::PutBytes => HttpMethod::Put,
    };
    let mut prepared = PreparedRequest {
        method,
        url: with_query(&request.url, &request.query),
        headers: request.headers.clone(),
        body: request.body.clone(),
    };
    if request.method == Method::PostJson && prepared.header("Content-Type").is_none() {
        prepared = prepared.with_header("Content-Type", crate::publish::JSON_CONTENT_TYPE);
    }
    prepared
}

/// Append `query` to `url`, keeping any query the URL already carries.
///
/// The `user/info` endpoint is a bare `…/user/info/`; `fields` is added on top
/// of it. Joining with the wrong separator would make TikTok read
/// `user/info/?fields` as one value.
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
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, b"{\"data\":{}}".to_vec()))]);
        let transport = transport(adapter);
        let request = HttpRequest::get(
            "https://open.tiktokapis.com/v2/user/info/?fields=open_id".to_owned(),
            vec![("extra".to_owned(), "A/B".to_owned())],
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Get);
        assert_eq!(
            sent[0].url,
            "https://open.tiktokapis.com/v2/user/info/?fields=open_id&extra=A%2FB"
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
                "https://open.tiktokapis.com/v2/user/info/".to_owned(),
                Vec::new(),
            ))
            .await
            .expect("the script answered");
        assert_eq!(
            transport.adapter().requests()[0].url,
            "https://open.tiktokapis.com/v2/user/info/"
        );
    }

    #[tokio::test]
    async fn a_json_post_keeps_its_body_and_states_its_type() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, b"{}".to_vec()))]);
        let transport = transport(adapter);
        let request = HttpRequest::post_json(
            "https://open.tiktokapis.com/v2/post/publish/video/init/".to_owned(),
            Vec::new(),
            vec![("Authorization".to_owned(), "Bearer SECRET-TOKEN".to_owned())],
            b"{\"post_info\":{}}".to_vec(),
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Post);
        assert_eq!(
            sent[0].url,
            "https://open.tiktokapis.com/v2/post/publish/video/init/"
        );
        assert_eq!(
            sent[0].header("content-type"),
            Some("application/json; charset=UTF-8")
        );
        assert_eq!(sent[0].header("authorization"), Some("Bearer SECRET-TOKEN"));
        assert_eq!(String::from_utf8_lossy(&sent[0].body), "{\"post_info\":{}}");
    }

    #[tokio::test]
    async fn a_binary_put_keeps_its_headers_and_its_bytes() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(201, b"{}".to_vec()))]);
        let transport = transport(adapter);
        let request = HttpRequest::put_bytes(
            "https://open-upload.tiktokapis.com/upload/1".to_owned(),
            vec![
                ("Content-Range".to_owned(), "bytes 0-2/3".to_owned()),
                ("Content-Length".to_owned(), "3".to_owned()),
            ],
            vec![0xde, 0xad, 0xbe],
        );

        transport.send(&request).await.expect("the script answered");

        let sent = transport.adapter().requests();
        assert_eq!(sent[0].method, HttpMethod::Put);
        assert_eq!(sent[0].header("content-range"), Some("bytes 0-2/3"));
        assert_eq!(sent[0].header("content-length"), Some("3"));
        assert_eq!(sent[0].body, vec![0xde, 0xad, 0xbe]);
    }

    #[tokio::test]
    async fn the_response_body_is_decoded_as_text() {
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(
            400,
            br#"{"error":{"code":"invalid_publish_id","message":"nope"}}"#.to_vec(),
        )
        .with_header("Content-Type", "application/json"))]);
        let transport = transport(adapter);

        let response = transport
            .send(&HttpRequest::get(
                "https://open.tiktokapis.com/v2/user/info/".to_owned(),
                Vec::new(),
            ))
            .await
            .expect("a 400 is still a response");

        assert_eq!(response.status, 400);
        assert!(!response.is_success());
        assert_eq!(response.header("content-type"), Some("application/json"));
        assert_eq!(
            response.body,
            r#"{"error":{"code":"invalid_publish_id","message":"nope"}}"#
        );
    }

    #[tokio::test]
    async fn a_bearer_token_in_a_failure_message_is_redacted() {
        let adapter = RecordingAdapter::scripted(vec![Err(HttpFailure::new(
            HttpFailureKind::Connect,
            "connection refused sending Authorization: Bearer SECRET-TOKEN",
        ))]);
        let transport = transport(adapter);
        let request = HttpRequest::get(
            "https://open.tiktokapis.com/v2/user/info/".to_owned(),
            Vec::new(),
        );

        let error = transport
            .send(&request)
            .await
            .expect_err("scripted failure");
        let rendered = error.to_string();

        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(rendered.contains("Bearer REDACTED"), "{rendered}");
    }

    #[tokio::test]
    async fn a_connect_failure_is_pre_send_and_a_timeout_is_not() {
        let connect = HttpTransport::new(RecordingAdapter::scripted(vec![Err(HttpFailure::new(
            HttpFailureKind::Connect,
            "dns failure",
        ))]));
        let error = connect
            .send(&HttpRequest::get(
                "https://open.tiktokapis.com/v2/user/info/",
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
                "https://open.tiktokapis.com/v2/user/info/",
                Vec::new(),
            ))
            .await
            .expect_err("scripted failure");
        assert_eq!(error.kind, TransportErrorKind::Timeout);
        assert!(!error.is_pre_send());
    }
}
