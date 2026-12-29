//! Wire-level tests for Instagram known-id readback + delete (M1.3 C6).
//!
//! Nothing here touches the network: [`FakeTransport`] replays scripted
//! responses and records requests, so every assertion is about the
//! request shape and the classified outcome. The semantics under test
//! (`H-15`): 200 with matching `id` -> `Found` (permalink as url);
//! Graph code 100 + subcode 33 -> `Absent`; everything else ->
//! `Unknown`, never `Absent`. Delete is `Unsupported` with the brief's
//! exact sentence and **zero** HTTP requests.

use std::collections::VecDeque;
use std::sync::Mutex;

use xpst_provider_instagram::{
    classify_readback, declaration, Clock, Credentials, DeleteOutcome, HttpRequest, HttpResponse,
    Publisher, Readback, Transport, TransportError, UNSUPPORTED_DELETE_MESSAGE,
};

struct FakeTransport {
    script: Mutex<VecDeque<Result<HttpResponse, TransportError>>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl FakeTransport {
    fn new(script: Vec<HttpResponse>) -> Self {
        Self::with_steps(script.into_iter().map(Ok).collect())
    }

    fn with_steps(steps: Vec<Result<HttpResponse, TransportError>>) -> Self {
        Self {
            script: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Transport for FakeTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        self.script
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or_else(|| {
                Err(TransportError::post_send(
                    "the fake transport had no response scripted",
                ))
            })
    }
}

#[derive(Default)]
struct FakeClock {
    now: Mutex<u64>,
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        *self.now.lock().expect("now lock")
    }

    async fn sleep_ms(&self, millis: u64) {
        *self.now.lock().expect("now lock") += millis;
    }
}

fn json(status: u16, body: &str) -> HttpResponse {
    HttpResponse::new(
        status,
        vec![("content-type".to_string(), "application/json".to_string())],
        body,
    )
}

fn credentials() -> Credentials {
    Credentials::new("token-abc", "17841400008460056")
}

const MEDIA_ID: &str = "17895695668004550";
const ABSENT_BODY: &str = r#"{"error":{"message":"Unsupported get request. Object with ID '17895695668004550' does not exist, cannot be loaded due to missing permissions, or does not support this operation","type":"OAuthException","code":100,"error_subcode":33,"fbtrace_id":"xyz"}}"#;

#[tokio::test]
async fn a_200_with_matching_id_is_found_with_the_permalink() {
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"id":"17895695668004550","permalink":"https://www.instagram.com/p/Cabc123/"}"#,
    )]);
    let clock = FakeClock::default();
    let creds = credentials();
    let publisher = Publisher::new(&transport, &clock, &creds);
    let outcome = publisher.readback_media(MEDIA_ID).await;
    assert_eq!(
        outcome,
        Readback::Found {
            post_id: MEDIA_ID.to_owned(),
            url: Some("https://www.instagram.com/p/Cabc123/".to_owned()),
        }
    );
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method.as_str(), "GET");
    assert!(request.url.ends_with(&format!("/{MEDIA_ID}")));
    assert_eq!(request.query_value("fields"), Some("id,permalink"));
}

#[tokio::test]
async fn a_200_without_a_permalink_is_found_with_no_url() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"17895695668004550"}"#)]);
    let clock = FakeClock::default();
    let creds = credentials();
    let publisher = Publisher::new(&transport, &clock, &creds);
    assert_eq!(
        publisher.readback_media(MEDIA_ID).await,
        Readback::Found {
            post_id: MEDIA_ID.to_owned(),
            url: None,
        }
    );
}

#[tokio::test]
async fn graph_100_subcode_33_is_absent() {
    let transport = FakeTransport::new(vec![json(400, ABSENT_BODY)]);
    let clock = FakeClock::default();
    let creds = credentials();
    let publisher = Publisher::new(&transport, &clock, &creds);
    assert_eq!(publisher.readback_media(MEDIA_ID).await, Readback::Absent);
}

#[test]
fn code_100_without_subcode_33_is_unknown_not_absent() {
    let body =
        r#"{"error":{"message":"Unsupported get request","type":"OAuthException","code":100}}"#;
    assert!(matches!(
        classify_readback(400, body, MEDIA_ID),
        Readback::Unknown { .. }
    ));
}

#[test]
fn subcode_33_without_code_100_is_unknown_not_absent() {
    let body =
        r#"{"error":{"message":"nope","type":"OAuthException","code":190,"error_subcode":33}}"#;
    assert!(matches!(
        classify_readback(400, body, MEDIA_ID),
        Readback::Unknown { .. }
    ));
}

#[test]
fn a_bare_404_is_unknown_not_absent() {
    // Instagram's absence proof is the 100/33 pair, not the status:
    // a bare 404 could be a routing or visibility failure.
    assert!(matches!(
        classify_readback(404, "{}", MEDIA_ID),
        Readback::Unknown { .. }
    ));
}

#[test]
fn a_200_naming_a_different_id_is_unknown() {
    assert!(matches!(
        classify_readback(200, r#"{"id":"999","permalink":"https://x"}"#, MEDIA_ID),
        Readback::Unknown { .. }
    ));
}

#[test]
fn a_200_without_an_id_is_unknown() {
    assert!(matches!(
        classify_readback(200, r#"{"permalink":"https://x"}"#, MEDIA_ID),
        Readback::Unknown { .. }
    ));
}

#[test]
fn a_malformed_200_body_is_unknown() {
    assert!(matches!(
        classify_readback(200, "<html>login</html>", MEDIA_ID),
        Readback::Unknown { .. }
    ));
}

#[test]
fn auth_throttle_and_server_errors_are_unknown_never_absent() {
    for (status, body) in [
        (
            401,
            r#"{"error":{"message":"bad token","code":190,"error_subcode":463}}"#,
        ),
        (403, r#"{"error":{"message":"permission","code":10}}"#),
        (429, r#"{"error":{"message":"slow down","code":4}}"#),
        (500, "internal error"),
        (502, ""),
    ] {
        assert!(
            matches!(
                classify_readback(status, body, MEDIA_ID),
                Readback::Unknown { .. }
            ),
            "status {status} must be Unknown"
        );
    }
}

#[tokio::test]
async fn a_transport_failure_is_unknown() {
    let transport = FakeTransport::with_steps(vec![Err(TransportError::post_send("reset"))]);
    let clock = FakeClock::default();
    let creds = credentials();
    let publisher = Publisher::new(&transport, &clock, &creds);
    assert!(matches!(
        publisher.readback_media(MEDIA_ID).await,
        Readback::Unknown { .. }
    ));
}

#[tokio::test]
async fn an_invalid_media_id_is_unknown_with_zero_requests() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let creds = credentials();
    let publisher = Publisher::new(&transport, &clock, &creds);
    for id in ["", "abc", "12/34", "id with spaces"] {
        assert!(matches!(
            publisher.readback_media(id).await,
            Readback::Unknown { .. }
        ));
    }
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn incomplete_credentials_are_unknown_with_zero_requests() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let empty = Credentials::new("", "");
    let publisher = Publisher::new(&transport, &clock, &empty);
    assert!(matches!(
        publisher.readback_media(MEDIA_ID).await,
        Readback::Unknown { .. }
    ));
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn delete_is_unsupported_with_the_brief_sentence_and_zero_requests() {
    // No script at all: any HTTP call would fail the transport, and the
    // request count proves none was even attempted.
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let creds = credentials();
    let publisher = Publisher::new(&transport, &clock, &creds);
    let outcome = publisher.delete_media(MEDIA_ID);
    assert_eq!(
        outcome,
        DeleteOutcome::Unsupported {
            detail: UNSUPPORTED_DELETE_MESSAGE.to_owned(),
        }
    );
    assert_eq!(
        UNSUPPORTED_DELETE_MESSAGE,
        "Instagram Graph API does not support deleting published media; delete it in the Instagram app."
    );
    assert_eq!(transport.request_count(), 0);
}

#[test]
fn the_capability_declaration_says_no_delete() {
    let declaration = declaration();
    assert!(!declaration.supports_delete);
    assert_eq!(declaration.delete_note, UNSUPPORTED_DELETE_MESSAGE);
}
