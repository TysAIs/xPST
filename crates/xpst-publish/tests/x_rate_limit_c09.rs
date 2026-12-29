//! Adapter-level C-09 proof (M1.3 chunk C5): an X publish answered 429
//! carrying ONLY reset headers (no `Retry-After`) must settle as
//! `ProviderOutcome::RateLimited` with a non-None `retry_after_ms`
//! derived from the longest reset header. Scripted transport only; no
//! live calls.
use std::time::{SystemTime, UNIX_EPOCH};
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent};
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome};
use xpst_provider_x::{Credentials, Response, TransportError};
use xpst_publish::x::{ScriptedTransport, XPublisherAdapter};

fn now_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

#[tokio::test]
async fn x_429_with_only_reset_headers_sets_retry_after_ms() {
    let now = now_s();
    let response = Response::new(429, "Too Many Requests")
        .with_header("x-rate-limit-reset", (now + 1800).to_string())
        .with_header("x-user-limit-24hour-reset", (now + 3600).to_string());
    let shared = std::sync::Arc::new(std::sync::Mutex::new(Some(ScriptedTransport::scripted(
        vec![Ok(response)],
    ))));
    let factory = move || -> Result<ScriptedTransport, TransportError> {
        Ok(shared
            .lock()
            .expect("script lock")
            .take()
            .unwrap_or_default())
    };
    let publisher = XPublisherAdapter::new(
        factory,
        Credentials::new("ck-test", "cs-test", "at-test", "as-test"),
    );
    let intent = DestinationIntent {
        platform: "x".to_owned(),
        content_type: xpst_core::content::ContentType::Text,
        mode: None,
        caption: "hi".to_owned(),
        media: Vec::new(),
        key: DeliveryKey::new("x", "hash"),
        visibility: None,
    };
    let outcome = publisher.publish(&intent).await;
    match outcome {
        ProviderOutcome::RateLimited { retry_after_ms, .. } => {
            let ms =
                retry_after_ms.expect("a reset-only 429 must set non-None retry_after_ms (C-09)");
            assert!(
                (ms - 3_600_000).abs() <= 10_000,
                "retry_after_ms {ms} not within 10s of the 24h reset window 3600000"
            );
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}
