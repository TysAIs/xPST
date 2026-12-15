//! Wire-level tests for X known-id readback + delete (M1.3 chunk C4).
//! FakeTransport only; no live calls.
use std::collections::VecDeque;
use xpst_provider_x::{
    classify_delete, classify_readback, Credentials, DeleteOutcome, Endpoints, Method, Readback,
    Request, Response, Transport, TransportError, XPublisher,
};

struct FakeTransport {
    requests: Vec<Request>,
    responses: VecDeque<Result<Response, TransportError>>,
}
impl FakeTransport {
    fn new(responses: Vec<Response>) -> Self {
        Self {
            requests: Vec::new(),
            responses: responses.into_iter().map(Ok).collect(),
        }
    }
    fn with_steps(steps: Vec<Result<Response, TransportError>>) -> Self {
        Self {
            requests: Vec::new(),
            responses: steps.into(),
        }
    }
}
impl Transport for FakeTransport {
    fn send(&mut self, request: &Request) -> Result<Response, TransportError> {
        self.requests.push(request.clone());
        self.responses
            .pop_front()
            .unwrap_or_else(|| Err(TransportError::Timeout))
    }
}
fn credentials() -> Credentials {
    Credentials::new("ck-test", "cs-test", "at-test", "as-test")
}
fn publisher(responses: Vec<Response>) -> XPublisher<FakeTransport> {
    XPublisher::new(FakeTransport::new(responses), credentials())
        .with_endpoints(Endpoints::new("https://api.test/2"))
}

#[test]
fn readback_found_and_request_is_exact_signed_get() {
    let mut x = publisher(vec![Response::new(
        200,
        r#"{"data":{"id":"123456","text":"hi"}}"#,
    )]);
    assert_eq!(x.readback_tweet("123456"), Readback::Found);
    let t = x.into_transport();
    assert_eq!(t.requests.len(), 1);
    assert_eq!(t.requests[0].method, Method::Get);
    assert_eq!(t.requests[0].url, "https://api.test/2/tweets/123456");
    let auth = t.requests[0]
        .header_value("Authorization")
        .expect("oauth header");
    assert!(auth.starts_with("OAuth "), "auth: {auth}");
    assert!(auth.contains("oauth_signature="), "auth: {auth}");
}

#[test]
fn readback_absent_on_404_and_not_found_shapes() {
    let mut x = publisher(vec![Response::new(
        404,
        r#"{"errors":[{"code":144,"message":"No status found"}]}"#,
    )]);
    assert_eq!(x.readback_tweet("123456"), Readback::Absent);
    let mut x = publisher(vec![Response::new(
        200,
        r#"{"errors":[{"title":"Not Found Error","detail":"missing"}]}"#,
    )]);
    assert_eq!(x.readback_tweet("123456"), Readback::Absent);
    assert_eq!(classify_readback(404, b"{}", "1"), Readback::Absent);
    assert_eq!(
        classify_readback(200, br#"{"title":"Not Found Error"}"#, "1"),
        Readback::Absent
    );
}

#[test]
fn readback_unknown_never_absent_on_errors() {
    for (status, body) in [
        (503u16, "{}"),
        (401, "{}"),
        (403, "{}"),
        (429, "{}"),
        (200, "not json"),
        (200, "{}"),
    ] {
        let mut x = publisher(vec![Response::new(status, body)]);
        assert!(
            matches!(x.readback_tweet("123456"), Readback::Unknown { .. }),
            "status {status}"
        );
    }
    // Mismatched id on 200 is Unknown, not Found.
    let mut x = publisher(vec![Response::new(200, r#"{"data":{"id":"999"}}"#)]);
    assert!(matches!(
        x.readback_tweet("123456"),
        Readback::Unknown { .. }
    ));
    // Transport failure is Unknown.
    let mut x = XPublisher::new(
        FakeTransport::with_steps(vec![Err(TransportError::Timeout)]),
        credentials(),
    )
    .with_endpoints(Endpoints::new("https://api.test/2"));
    assert!(matches!(
        x.readback_tweet("123456"),
        Readback::Unknown { .. }
    ));
    // Invalid id: Unknown with zero requests.
    let mut x = publisher(vec![]);
    assert!(matches!(x.readback_tweet("abc"), Readback::Unknown { .. }));
    assert_eq!(x.into_transport().requests.len(), 0);
}

#[test]
fn delete_deleted_on_true_flag_and_request_is_exact_signed_delete() {
    let mut x = publisher(vec![Response::new(200, r#"{"data":{"deleted":true}}"#)]);
    assert_eq!(
        x.delete_tweet("123456"),
        DeleteOutcome::Deleted {
            already_absent: false
        }
    );
    let t = x.into_transport();
    assert_eq!(t.requests.len(), 1);
    assert_eq!(t.requests[0].method, Method::Delete);
    assert_eq!(t.requests[0].url, "https://api.test/2/tweets/123456");
    assert!(t.requests[0]
        .header_value("Authorization")
        .expect("oauth")
        .starts_with("OAuth "));
}

#[test]
fn delete_already_absent_on_404_and_codes_144_34() {
    for body in [
        r#"{"errors":[{"code":144,"message":"No status found with that ID"}]}"#,
        r#"{"errors":[{"code":34,"message":"Sorry, that page does not exist"}]}"#,
        r#"{"errors":[{"title":"Not Found Error"}]}"#,
    ] {
        let mut x = publisher(vec![Response::new(404, body)]);
        assert_eq!(
            x.delete_tweet("123456"),
            DeleteOutcome::Deleted {
                already_absent: true
            },
            "body {body}"
        );
    }
    assert_eq!(
        classify_delete(404, b""),
        DeleteOutcome::Deleted {
            already_absent: true
        }
    );
}

#[test]
fn delete_pending_never_deleted_on_unsettled_outcomes() {
    for (status, body) in [
        (200u16, r#"{"data":{"deleted":false}}"#),
        (200, r#"{"data":{}}"#),
        (200, "not json"),
        (401, "{}"),
        (403, "{}"),
        (429, "{}"),
        (500, "{}"),
        (503, "{}"),
    ] {
        let mut x = publisher(vec![Response::new(status, body)]);
        assert!(
            matches!(x.delete_tweet("123456"), DeleteOutcome::Pending { .. }),
            "status {status} body {body}"
        );
    }
    let mut x = XPublisher::new(
        FakeTransport::with_steps(vec![Err(TransportError::PostSendIo("reset".into()))]),
        credentials(),
    )
    .with_endpoints(Endpoints::new("https://api.test/2"));
    assert!(matches!(
        x.delete_tweet("123456"),
        DeleteOutcome::Pending { .. }
    ));
    // Invalid id: Pending with zero requests.
    let mut x = publisher(vec![]);
    assert!(matches!(x.delete_tweet(""), DeleteOutcome::Pending { .. }));
    assert_eq!(x.into_transport().requests.len(), 0);
}
