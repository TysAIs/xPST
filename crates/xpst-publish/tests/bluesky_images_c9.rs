//! C9 / H-10 adapter wiring: an image intent must reach
//! `BlueskyProvider::publish_images` (recorded as uploadBlob +
//! putRecord carrying images), never the video refusal.

use xpst_core::content::ContentType;
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent, MediaRef};
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome};
use xpst_provider_bluesky::fake::FakeTransport;
use xpst_provider_bluesky::BlueskyCredentials;
use xpst_publish::bluesky::BlueskyPublisher;

const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];

#[tokio::test]
async fn an_image_intent_calls_publish_images() {
    let dir = std::env::temp_dir().join(format!("xpst-c9-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("photo.png");
    std::fs::write(&path, PNG).unwrap();

    let fake = FakeTransport::new();
    let publisher = BlueskyPublisher::with_transport(
        fake.clone(),
        BlueskyCredentials::new("handle.test", "pw"),
    );
    let intent = DestinationIntent {
        platform: "bluesky".to_owned(),
        content_type: ContentType::Image,
        mode: None,
        caption: "a photo".to_owned(),
        media: vec![MediaRef::new(path.to_string_lossy(), "hash-1")],
        key: DeliveryKey::new("bluesky", "content-hash-img"),
        visibility: None,
    };
    let outcome = publisher.publish(&intent).await;
    let ProviderOutcome::Published {
        metadata, handle, ..
    } = outcome
    else {
        panic!("expected Published, got {outcome:?}");
    };
    assert_eq!(metadata["content_type"], serde_json::json!("image"));
    assert_eq!(metadata["images"], serde_json::json!(1));
    // L-02: handle is the session's handle, not the configured identifier.
    assert_eq!(handle.as_deref(), Some("xpst-fake.example"));
    let nsids: Vec<&str> = fake.calls().iter().map(|c| c.nsid()).collect();
    assert!(nsids.contains(&"com.atproto.repo.uploadBlob"), "{nsids:?}");
    assert!(nsids.contains(&"com.atproto.repo.putRecord"), "{nsids:?}");
    let drafts = fake.drafts();
    assert_eq!(drafts.len(), 1);
    assert_eq!(
        drafts[0].images.len(),
        1,
        "the putRecord draft carries the image"
    );
    std::fs::remove_dir_all(&dir).ok();
}
