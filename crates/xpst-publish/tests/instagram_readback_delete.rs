//! The Instagram adapter's known-id readback + delete wiring (M1.3 C6).
//!
//! Nothing here touches the network. Readback maps the provider's
//! tri-state onto the pipeline's `ReconcileOutcome` verbatim; delete is
//! the provider's honest `Unsupported` with zero HTTP calls, including
//! on a configured-but-refusing (unconfigured) adapter.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use xpst_pipeline::provider::ReconcileOutcome;
use xpst_provider_instagram::{
    Clock, Credentials, DeleteOutcome, HttpRequest, HttpResponse, Transport, TransportError,
    UNSUPPORTED_DELETE_MESSAGE,
};
use xpst_publish::instagram::InstagramPublisherAdapter;

#[derive(Clone, Default)]
struct ScriptedTransport {
    steps: Arc<Mutex<VecDeque<Result<HttpResponse, TransportError>>>>,
    requests: Arc<Mutex<Vec<HttpRequest>>>,
}

impl ScriptedTransport {
    fn replies(responses: Vec<HttpResponse>) -> Self {
        Self {
            steps: Arc::new(Mutex::new(responses.into_iter().map(Ok).collect())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }
}

impl Transport for ScriptedTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        self.steps
            .lock()
            .expect("steps lock")
            .pop_front()
            .unwrap_or_else(|| {
                Err(TransportError::post_send(
                    "the scripted transport had no answer scripted",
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

const MEDIA_ID: &str = "17895695668004550";

fn adapter(
    transport: ScriptedTransport,
) -> InstagramPublisherAdapter<ScriptedTransport, FakeClock> {
    InstagramPublisherAdapter::new(
        transport,
        FakeClock::default(),
        Credentials::new("token-abc", "17841400008460056"),
    )
}

#[tokio::test]
async fn readback_found_maps_to_found_with_the_permalink() {
    let transport = ScriptedTransport::replies(vec![json(
        200,
        r#"{"id":"17895695668004550","permalink":"https://www.instagram.com/p/Cabc123/"}"#,
    )]);
    let outcome = adapter(transport).readback_known_id(MEDIA_ID).await;
    assert_eq!(
        outcome,
        ReconcileOutcome::Found {
            post_id: MEDIA_ID.to_owned(),
            url: Some("https://www.instagram.com/p/Cabc123/".to_owned()),
        }
    );
}

#[tokio::test]
async fn readback_100_33_maps_to_absent() {
    let transport = ScriptedTransport::replies(vec![json(
        400,
        r#"{"error":{"message":"Unsupported get request","type":"OAuthException","code":100,"error_subcode":33}}"#,
    )]);
    let outcome = adapter(transport).readback_known_id(MEDIA_ID).await;
    assert_eq!(outcome, ReconcileOutcome::Absent);
}

#[tokio::test]
async fn readback_errors_map_to_unknown_never_absent() {
    let transport = ScriptedTransport::replies(vec![json(500, "boom")]);
    let outcome = adapter(transport).readback_known_id(MEDIA_ID).await;
    assert!(matches!(outcome, ReconcileOutcome::Unknown { .. }));
}

#[tokio::test]
async fn delete_is_unsupported_with_zero_http_calls() {
    let transport = ScriptedTransport::replies(vec![]);
    let handle = transport.clone();
    let outcome = adapter(transport).delete_known_id(MEDIA_ID).await;
    assert_eq!(
        outcome,
        DeleteOutcome::Unsupported {
            detail: UNSUPPORTED_DELETE_MESSAGE.to_owned(),
        }
    );
    assert_eq!(handle.count(), 0);
}

#[tokio::test]
async fn delete_is_unsupported_even_when_unconfigured() {
    let transport = ScriptedTransport::replies(vec![]);
    let handle = transport.clone();
    let refusing =
        InstagramPublisherAdapter::unavailable(transport, FakeClock::default(), "not configured");
    let outcome = refusing.delete_known_id(MEDIA_ID).await;
    assert_eq!(
        outcome,
        DeleteOutcome::Unsupported {
            detail: UNSUPPORTED_DELETE_MESSAGE.to_owned(),
        }
    );
    assert_eq!(handle.count(), 0);
}
