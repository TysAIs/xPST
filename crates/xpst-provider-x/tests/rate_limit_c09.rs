//! Wire-level tests for X C-09 rate-limit headers (M1.3 chunk C5).
//! FakeTransport only; no live calls.
//!
//! C-09: parse `x-user-limit-24hour-reset`, `x-app-limit-24hour-reset`,
//! `x-rate-limit-reset` and numeric or HTTP-date `Retry-After` into
//! `retry_after_ms = max(...)`. Before this chunk the C4 readback and
//! delete paths dropped the headers entirely: a 429 settled as
//! `Unknown` / `Pending` with no window at all.
use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};
use xpst_provider_x::error::from_response;
use xpst_provider_x::{
    rate_limit_retry_after_ms, Credentials, DeleteOutcome, Endpoints, Readback, Request, Response,
    Transport, TransportError, XPublisher,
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
fn now_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

/// A window within 10 s of the expected value: the header epochs are
/// computed from the test's own clock, and the provider reads its clock
/// a moment later.
fn assert_window(actual: Option<i64>, expected_ms: i64) {
    let actual = actual.expect("retry_after_ms must be Some on a headed 429");
    assert!(
        (actual - expected_ms).abs() <= 10_000,
        "retry_after_ms {actual} not within 10s of expected {expected_ms}"
    );
}

#[test]
fn delete_429_carries_max_of_reset_headers() {
    let now = now_s();
    let response = Response::new(429, "Too Many Requests")
        .with_header("x-rate-limit-reset", (now + 3600).to_string())
        .with_header("x-user-limit-24hour-reset", (now + 7200).to_string())
        .with_header("x-app-limit-24hour-reset", (now + 1800).to_string())
        .with_header("Retry-After", "60");
    let mut x = publisher(vec![response]);
    match x.delete_tweet("123456") {
        DeleteOutcome::Pending { retry_after_ms, .. } => assert_window(retry_after_ms, 7_200_000),
        other => panic!("expected Pending, got {other:?}"),
    }
}

#[test]
fn readback_429_carries_max_of_reset_headers() {
    let now = now_s();
    let response = Response::new(429, "Too Many Requests")
        .with_header("x-rate-limit-reset", (now + 3600).to_string())
        .with_header("x-user-limit-24hour-reset", (now + 7200).to_string());
    let mut x = publisher(vec![response]);
    match x.readback_tweet("123456") {
        Readback::Unknown { retry_after_ms, .. } => assert_window(retry_after_ms, 7_200_000),
        other => panic!("expected Unknown, got {other:?}"),
    }
}

#[test]
fn retry_after_wins_when_it_is_the_longest_window() {
    let now = now_s();
    let response = Response::new(429, "Too Many Requests")
        .with_header("x-rate-limit-reset", (now + 60).to_string())
        .with_header("Retry-After", "900");
    let mut x = publisher(vec![response]);
    match x.delete_tweet("123456") {
        DeleteOutcome::Pending { retry_after_ms, .. } => assert_window(retry_after_ms, 900_000),
        other => panic!("expected Pending, got {other:?}"),
    }
}

#[test]
fn http_date_retry_after_produces_a_window_on_delete() {
    let response = Response::new(429, "Too Many Requests")
        .with_header("Retry-After", "Wed, 21 Oct 2099 07:28:00 GMT");
    let mut x = publisher(vec![response]);
    match x.delete_tweet("123456") {
        DeleteOutcome::Pending { retry_after_ms, .. } => {
            let ms = retry_after_ms.expect("an HTTP-date Retry-After must produce a window");
            assert!(ms > 0, "window must be positive, got {ms}");
        }
        other => panic!("expected Pending, got {other:?}"),
    }
}

#[test]
fn a_429_without_headers_carries_no_window() {
    let mut x = publisher(vec![Response::new(429, "Too Many Requests")]);
    match x.delete_tweet("123456") {
        DeleteOutcome::Pending { retry_after_ms, .. } => assert_eq!(retry_after_ms, None),
        other => panic!("expected Pending, got {other:?}"),
    }
    let mut x = publisher(vec![Response::new(429, "Too Many Requests")]);
    match x.readback_tweet("123456") {
        Readback::Unknown { retry_after_ms, .. } => assert_eq!(retry_after_ms, None),
        other => panic!("expected Unknown, got {other:?}"),
    }
}

#[test]
fn code_88_on_a_non_429_delete_also_carries_the_window() {
    let now = now_s();
    let body = r#"{"errors":[{"code":88,"message":"Rate limit exceeded"}]}"#;
    let response =
        Response::new(403, body).with_header("x-rate-limit-reset", (now + 1800).to_string());
    let mut x = publisher(vec![response]);
    match x.delete_tweet("123456") {
        DeleteOutcome::Pending { retry_after_ms, .. } => assert_window(retry_after_ms, 1_800_000),
        other => panic!("expected Pending, got {other:?}"),
    }
}

#[test]
fn non_rate_limit_failures_carry_no_window() {
    let now = now_s();
    // A stray reset header on a 503 must not invent a rate-limit window.
    let response =
        Response::new(503, "{}").with_header("x-rate-limit-reset", (now + 3600).to_string());
    let mut x = publisher(vec![response]);
    match x.delete_tweet("123456") {
        DeleteOutcome::Pending { retry_after_ms, .. } => assert_eq!(retry_after_ms, None),
        other => panic!("expected Pending, got {other:?}"),
    }
}

#[test]
fn publish_error_reset_only_429_sets_a_window() {
    // The salvage C5 acceptance shape at the provider boundary: a 429
    // carrying ONLY reset headers (no Retry-After) must still produce a
    // non-None window — the audit-limits H1 failure was exactly this
    // case settling with retry_after_ms: None downstream.
    let now = now_s();
    let response = Response::new(429, "Too Many Requests")
        .with_header("x-user-limit-24hour-reset", (now + 3600).to_string());
    let ms = rate_limit_retry_after_ms(&response, SystemTime::now());
    assert_window(ms, 3_600_000);
    let error = from_response(&response);
    let seconds = error
        .retry_after_seconds()
        .expect("reset-only 429 must set retry_after_seconds");
    assert!(
        (3_500..=3_600).contains(&seconds),
        "retry_after_seconds {seconds} not derived from the reset header"
    );
    assert_eq!(error.rate_limit_reset(), Some(now + 3600));
}
