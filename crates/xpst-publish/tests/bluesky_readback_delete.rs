//! Chunk C7 adapter tests: `BlueskyPublisher` exposes the provider's
//! known-id readback (full `cid`/`handle`/`rkey`, `H-03`) and delete
//! (collection guard `H-15`, 404 → `Deleted`) as inherent methods,
//! against the fake transport only.

use xpst_core::content::ContentType;
use xpst_pipeline::intent::MediaRef;
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent};
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome, ReconcileOutcome};
use xpst_provider_bluesky::fake::{FakeTransport, FAKE_HANDLE};
use xpst_provider_bluesky::{BlueskyCredentials, DeleteOutcome, ReadbackState, TransportError};
use xpst_publish::bluesky::{BlueskyPublisher, PLATFORM};

const UNKNOWN_URI: &str = "at://did:plc:xpstfakeaccount/app.bsky.feed.post/3knothere";

fn publisher(fake: FakeTransport) -> BlueskyPublisher<FakeTransport> {
    BlueskyPublisher::with_transport(fake, BlueskyCredentials::new("handle.test", "pw"))
}

fn intent(caption: &str) -> DestinationIntent {
    DestinationIntent {
        platform: PLATFORM.to_owned(),
        content_type: ContentType::Text,
        mode: None,
        caption: caption.to_owned(),
        media: Vec::<MediaRef>::new(),
        key: DeliveryKey::new(PLATFORM, "content-hash-0001"),
        visibility: None,
    }
}

#[tokio::test]
async fn readback_known_id_finds_a_published_post_with_its_web_url() {
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let outcome = publisher.publish(&intent("hello")).await;
    let ProviderOutcome::Published { post_id, .. } = outcome else {
        panic!("expected a publish, got {outcome:?}");
    };

    let reconciled = publisher.readback_known_id(&post_id).await;

    let rkey = post_id.rsplit('/').next().unwrap_or_default();
    assert_eq!(
        reconciled,
        ReconcileOutcome::Found {
            post_id: post_id.clone(),
            url: Some(format!(
                "https://bsky.app/profile/{FAKE_HANDLE}/post/{rkey}"
            )),
        }
    );
}

#[tokio::test]
async fn readback_known_id_full_carries_cid_handle_and_rkey() {
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let outcome = publisher.publish(&intent("hello")).await;
    let ProviderOutcome::Published {
        post_id,
        cid: published_cid,
        ..
    } = outcome
    else {
        panic!("expected a publish, got {outcome:?}");
    };

    let readback = publisher.readback_known_id_full(&post_id).await;

    assert_eq!(readback.state, ReadbackState::Verified);
    assert_eq!(readback.cid, published_cid);
    assert_eq!(readback.handle.as_deref(), Some(FAKE_HANDLE));
    assert_eq!(readback.rkey.as_deref(), post_id.rsplit('/').next());
}

#[tokio::test]
async fn readback_known_id_answers_absent_for_a_missing_record() {
    let fake = FakeTransport::new();
    let publisher = publisher(fake);

    assert_eq!(
        publisher.readback_known_id(UNKNOWN_URI).await,
        ReconcileOutcome::Absent
    );
}

#[tokio::test]
async fn readback_known_id_stays_unknown_when_the_pds_cannot_be_asked() {
    let fake = FakeTransport::new();
    fake.fail_get(TransportError::Upstream {
        status: 503,
        detail: "ServiceUnavailable".to_owned(),
    });
    let publisher = publisher(fake);

    let reconciled = publisher.readback_known_id(UNKNOWN_URI).await;

    assert!(
        matches!(reconciled, ReconcileOutcome::Unknown { .. }),
        "an unanswerable readback must stay blocked: {reconciled:?}"
    );
}

#[tokio::test]
async fn delete_known_id_deletes_and_the_record_reads_back_absent() {
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let outcome = publisher.publish(&intent("soon gone")).await;
    let ProviderOutcome::Published { post_id, .. } = outcome else {
        panic!("expected a publish, got {outcome:?}");
    };

    let report = publisher.delete_known_id(&post_id).await;

    assert_eq!(report.outcome, DeleteOutcome::Deleted);
    assert!(report.is_deleted());
    assert_eq!(
        publisher.readback_known_id(&post_id).await,
        ReconcileOutcome::Absent
    );
}

#[tokio::test]
async fn delete_known_id_of_an_absent_post_is_deleted() {
    let fake = FakeTransport::new();
    let publisher = publisher(fake);

    let report = publisher.delete_known_id(UNKNOWN_URI).await;

    assert_eq!(report.outcome, DeleteOutcome::Deleted);
    assert!(
        report
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("already absent"),
        "{:?}",
        report.detail
    );
}

#[tokio::test]
async fn delete_known_id_refuses_a_profile_record_with_zero_calls() {
    let fake = FakeTransport::new();
    let publisher = publisher(fake);

    let report = publisher
        .delete_known_id("at://did:plc:xpstfakeaccount/app.bsky.actor.profile/self")
        .await;

    assert_eq!(report.outcome, DeleteOutcome::Refused);
    assert!(!report.is_deleted());
    assert_eq!(
        publisher.transport().call_count(),
        0,
        "the collection guard fires before any network call"
    );
}
