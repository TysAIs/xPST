//! Chunk C8 (`C-11`) at the publish-adapter seam: republishing the same
//! intent is an idempotent `putRecord` upsert — the same post id, one
//! record on the fake PDS, no `createRecord` on the wire.

use xpst_core::content::ContentType;
use xpst_pipeline::intent::MediaRef;
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent};
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome};
use xpst_provider_bluesky::fake::FakeTransport;
use xpst_provider_bluesky::BlueskyCredentials;
use xpst_publish::bluesky::{BlueskyPublisher, PLATFORM};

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
async fn republishing_the_same_intent_is_one_record_at_the_same_id() {
    let fake = FakeTransport::new();
    let publisher = publisher(fake);

    let first = publisher.publish(&intent("hello")).await;
    let second = publisher.publish(&intent("hello")).await;

    let ProviderOutcome::Published {
        post_id: first_id, ..
    } = first
    else {
        panic!("expected a publish, got {first:?}");
    };
    let ProviderOutcome::Published {
        post_id: second_id, ..
    } = second
    else {
        panic!("expected the retry to be published, got {second:?}");
    };
    assert_eq!(first_id, second_id);
    assert_eq!(publisher.provider().transport().record_count(), 1);
    assert_eq!(publisher.provider().transport().duplicate_rkey_writes(), 1);
    assert!(
        publisher
            .provider()
            .transport()
            .calls()
            .iter()
            .all(|call| call.nsid() != "com.atproto.repo.createRecord"),
        "the adapter write path must not use strict createRecord"
    );
}
