//! Wire-level tests for YouTube delete (M1.3 chunk 2, C2).
use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;
use xpst_provider_youtube::delete::{classify_delete, delete_url, delete_video, DeleteOutcome};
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

const NOT_FOUND_BODY: &[u8] = br#"{"error":{"code":404,"message":"The requested video was not found.","errors":[{"message":"The requested video was not found.","domain":"youtube.video","reason":"videoNotFound"}]}}"#;

#[test]
fn deleted_on_204_and_request_is_exact() {
    let transport = FakeTransport::scripted(vec![Ok(HttpResponse::new(204))]);
    let verdict = block_on(delete_video(&transport, &ok_token(), "vid123"));
    assert_eq!(
        verdict,
        DeleteOutcome::Deleted {
            already_absent: false
        }
    );
    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::Delete);
    assert_eq!(
        sent[0].url,
        "https://www.googleapis.com/youtube/v3/videos?id=vid123"
    );
    assert_eq!(delete_url("vid123"), sent[0].url);
    assert_eq!(sent[0].header("Authorization"), Some("Bearer test-token"));
}

#[test]
fn deleted_already_absent_on_404_video_not_found() {
    let transport = FakeTransport::scripted(vec![Ok(
        HttpResponse::new(404).with_body(NOT_FOUND_BODY.to_vec())
    )]);
    assert_eq!(
        block_on(delete_video(&transport, &ok_token(), "gone1")),
        DeleteOutcome::Deleted {
            already_absent: true
        }
    );
    assert_eq!(
        classify_delete(404, NOT_FOUND_BODY),
        DeleteOutcome::Deleted {
            already_absent: true
        }
    );
    assert_eq!(
        classify_delete(204, b""),
        DeleteOutcome::Deleted {
            already_absent: false
        }
    );
}

#[test]
fn pending_on_auth_server_transport_token_and_unproven_404() {
    for status in [401u16, 403, 500, 503] {
        let t =
            FakeTransport::scripted(vec![
                Ok(HttpResponse::new(status).with_body(b"{}".to_vec())),
            ]);
        assert!(
            matches!(
                block_on(delete_video(&t, &ok_token(), "x")),
                DeleteOutcome::Pending { .. }
            ),
            "status {status}"
        );
    }
    // A 404 without the videoNotFound reason does not prove absence.
    let t = FakeTransport::scripted(vec![Ok(HttpResponse::new(404).with_body(b"{}".to_vec()))]);
    assert!(matches!(
        block_on(delete_video(&t, &ok_token(), "x")),
        DeleteOutcome::Pending { .. }
    ));
    let t = FakeTransport::scripted(vec![Err(TransportError::network("down"))]);
    assert!(matches!(
        block_on(delete_video(&t, &ok_token(), "x")),
        DeleteOutcome::Pending { .. }
    ));
    let bad = FixedToken(Err(TokenError::Fatal {
        detail: "no credentials".into(),
    }));
    let t = FakeTransport::scripted(vec![]);
    assert!(matches!(
        block_on(delete_video(&t, &bad, "x")),
        DeleteOutcome::Pending { .. }
    ));
    assert!(
        t.requests().is_empty(),
        "no request may be sent without a token"
    );
}
