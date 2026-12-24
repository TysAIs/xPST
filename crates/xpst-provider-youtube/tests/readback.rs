//! Wire-level tests for known-id YouTube readback (M1.3 chunk 1).
use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;
use xpst_provider_youtube::readback::{classify_readback, readback, readback_url, Readback};
use xpst_provider_youtube::token::{AccessToken, TokenError, TokenSource};
use xpst_provider_youtube::transport::{
    HttpRequest, HttpResponse, Method, Transport, TransportError,
};

#[derive(Default)]
struct FakeTransport {
    script: Mutex<VecDeque<Result<HttpResponse, TransportError>>>,
    sent: Mutex<Vec<HttpRequest>>,
}
impl FakeTransport {
    fn scripted(steps: Vec<Result<HttpResponse, TransportError>>) -> Self {
        Self {
            script: Mutex::new(steps.into()),
            sent: Mutex::new(Vec::new()),
        }
    }
    fn requests(&self) -> Vec<HttpRequest> {
        self.sent.lock().unwrap().clone()
    }
}
impl Transport for FakeTransport {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, TransportError>> + Send {
        self.sent.lock().unwrap().push(request);
        let next = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(TransportError::fatal("script exhausted")));
        async move { next }
    }
}
struct FixedToken(Result<AccessToken, TokenError>);
impl TokenSource for FixedToken {
    fn access_token(&self) -> impl Future<Output = Result<AccessToken, TokenError>> + Send {
        let v = self.0.clone();
        async move { v }
    }
}
fn block_on<F: Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(f)
}
fn ok_token() -> FixedToken {
    FixedToken(Ok(AccessToken::new("test-token", None)))
}

#[test]
fn found_when_items_non_empty_and_request_is_exact() {
    let body = br#"{"items":[{"id":"vid123","status":{"uploadStatus":"processed"}}]}"#;
    let transport =
        FakeTransport::scripted(vec![Ok(HttpResponse::new(200).with_body(body.to_vec()))]);
    let verdict = block_on(readback(&transport, &ok_token(), "vid123"));
    assert_eq!(verdict, Readback::Found);
    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::Get);
    assert_eq!(
        sent[0].url,
        "https://www.googleapis.com/youtube/v3/videos?part=status&id=vid123"
    );
    assert_eq!(readback_url("vid123"), sent[0].url);
}

#[test]
fn absent_when_items_empty_on_200() {
    let transport = FakeTransport::scripted(vec![Ok(
        HttpResponse::new(200).with_body(br#"{"items":[]}"#.to_vec())
    )]);
    assert_eq!(
        block_on(readback(&transport, &ok_token(), "gone1")),
        Readback::Absent
    );
    assert_eq!(classify_readback(200, br#"{"items":[]}"#), Readback::Absent);
}

#[test]
fn unknown_on_error_status_transport_and_malformed() {
    let t = FakeTransport::scripted(vec![Ok(HttpResponse::new(500).with_body(b"{}".to_vec()))]);
    assert!(matches!(
        block_on(readback(&t, &ok_token(), "x")),
        Readback::Unknown { .. }
    ));
    let t = FakeTransport::scripted(vec![Err(TransportError::network("down"))]);
    assert!(matches!(
        block_on(readback(&t, &ok_token(), "x")),
        Readback::Unknown { .. }
    ));
    assert!(matches!(
        classify_readback(200, b"not json"),
        Readback::Unknown { .. }
    ));
    assert!(matches!(
        classify_readback(404, br#"{"items":[{"id":"x"}]}"#),
        Readback::Unknown { .. }
    ));
}
