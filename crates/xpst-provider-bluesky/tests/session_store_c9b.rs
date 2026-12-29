//! Chunk 9b debt closure, wire-level against `FakeTransport` only:
//! D-C9-1 cross-process session persistence (§4.2 fix 3), D-C9-2 #tag
//! facets (§4.3.3), D-C9-4 magic-byte matches-none refusal (§4.3.2),
//! D-C9-3 aspectRatio from parsed image headers (§4.3.1).

use std::sync::{Arc, Mutex};

use xpst_provider_bluesky::capabilities::check_image;
use xpst_provider_bluesky::fake::{Call, FakeTransport};
use xpst_provider_bluesky::{
    AspectRatio, BlueskyCredentials, BlueskyProvider, ImageInput, RefusalCode, Session,
    SessionStore,
};

#[derive(Default)]
struct MemoryStore {
    slot: Mutex<Option<String>>,
}

impl SessionStore for MemoryStore {
    fn load_session(&self) -> Option<String> {
        self.slot.lock().unwrap().clone()
    }
    fn save_session(&self, serialized: &str) {
        *self.slot.lock().unwrap() = Some(serialized.to_owned());
    }
    fn clear_session(&self) {
        *self.slot.lock().unwrap() = None;
    }
}

fn provider(fake: FakeTransport, store: &Arc<MemoryStore>) -> BlueskyProvider<FakeTransport> {
    BlueskyProvider::new(
        fake,
        BlueskyCredentials::new("bot.example", "app-password-1234"),
    )
    .with_session_store(store.clone())
}

fn create_sessions(fake: &FakeTransport) -> usize {
    fake.calls()
        .iter()
        .filter(|call| matches!(call, Call::CreateSession { .. }))
        .count()
}

fn refresh_sessions(fake: &FakeTransport) -> usize {
    fake.calls()
        .iter()
        .filter(|call| matches!(call, Call::RefreshSession))
        .count()
}

/// §4.2 test matrix: two provider PROCESSES (two provider instances, no
/// shared in-process cache) over one persisted `bluesky_session`
/// execute exactly 1 createSession total.
#[tokio::test]
async fn a_fresh_provider_reuses_the_persisted_session() {
    let fake = FakeTransport::new();
    let store = Arc::new(MemoryStore::default());
    let first = provider(fake.clone(), &store);
    assert!(first.publish_text("first process").await.is_published());
    assert_eq!(create_sessions(&fake), 1);
    assert!(
        store.load_session().is_some(),
        "the first process must persist its session"
    );

    let second = provider(fake.clone(), &store);
    assert!(second.publish_text("second process").await.is_published());
    assert_eq!(
        create_sessions(&fake),
        1,
        "the fresh provider must reuse the stored session, not createSession again"
    );
}

/// A stored session the PDS has expired is refreshed once (§4.2 fix 3
/// recovery), still with zero createSession calls.
#[tokio::test]
async fn a_stored_expired_session_is_refreshed_not_recreated() {
    let fake = FakeTransport::new();
    fake.fail_create_once(xpst_provider_bluesky::TransportError::Unauthorized {
        detail: "ExpiredToken: token expired".to_owned(),
    });
    let store = Arc::new(MemoryStore::default());
    let stale = Session {
        did: "did:plc:xpstfakeaccount".to_owned(),
        handle: "xpst-fake.example".to_owned(),
        access_jwt: "stale-access".to_owned(),
        refresh_jwt: Some("stale-refresh".to_owned()),
    };
    store.save_session(&stale.to_store_string());

    let fresh = provider(fake.clone(), &store);
    let outcome = fresh.publish_text("after restart").await;
    assert!(outcome.is_published(), "{outcome:?}");
    assert_eq!(create_sessions(&fake), 0, "no createSession at all");
    assert_eq!(refresh_sessions(&fake), 1, "exactly one refreshSession");
    let persisted = Session::from_store_string(&store.load_session().unwrap()).unwrap();
    assert_ne!(
        persisted.access_jwt, "stale-access",
        "refreshed session persisted"
    );
}

/// §4.3.3 / §7 matrix row: the Wikipedia/emoji string keeps its link
/// facet and `#rust` gains a #tag facet with exact byte ranges.
#[tokio::test]
async fn hashtag_gets_a_tag_facet_with_exact_byte_range() {
    let fake = FakeTransport::new();
    let provider = BlueskyProvider::new(
        fake.clone(),
        BlueskyCredentials::new("bot.example", "app-password-1234"),
    );
    let text = "https://en.wikipedia.org/wiki/Rust_(programming_language)🔥 #rust";
    assert!(provider.publish_text(text).await.is_published());
    let drafts = fake.drafts();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].facets.len(), 1, "one link facet");
    assert_eq!(
        &text[drafts[0].facets[0].byte_start..drafts[0].facets[0].byte_end],
        "https://en.wikipedia.org/wiki/Rust_(programming_language)"
    );
    assert_eq!(drafts[0].tag_facets.len(), 1, "one tag facet");
    let tag = &drafts[0].tag_facets[0];
    assert_eq!(tag.tag, "rust");
    assert_eq!(&text[tag.byte_start..tag.byte_end], "#rust");
}

#[tokio::test]
async fn non_tags_get_no_tag_facet() {
    let fake = FakeTransport::new();
    let provider = BlueskyProvider::new(
        fake.clone(),
        BlueskyCredentials::new("bot.example", "app-password-1234"),
    );
    // Numeric-only body, glued-to-word #, and a # inside a URL.
    assert!(provider
        .publish_text("n #123 a#b https://example.com/#frag")
        .await
        .is_published());
    let drafts = fake.drafts();
    assert!(
        drafts[0].tag_facets.is_empty(),
        "no tag facets expected: {:?}",
        drafts[0].tag_facets
    );
}

/// §4.3.2 literal rule: bytes matching none of the four formats refuse.
#[test]
fn bytes_matching_no_known_format_are_refused() {
    let refusal = check_image("photo.png", b"this is not an image at all").unwrap_err();
    assert_eq!(refusal.code, RefusalCode::ImageUnsupportedType);
    let refusal = check_image("photo.jpg", &[0u8; 64]).unwrap_err();
    assert_eq!(refusal.code, RefusalCode::ImageUnsupportedType);
    // A real format under its own name still passes.
    assert!(check_image(
        "photo.png",
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9, 9]
    )
    .is_ok());
}

fn png_with_dims(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(&13u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

fn jpeg_with_dims(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    bytes.extend_from_slice(&[0u8; 14]);
    bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    bytes
}

/// §4.3.1: dimensions parsed from the actual headers ride the draft;
/// an unparseable header omits aspectRatio instead of guessing.
#[tokio::test]
async fn aspect_ratio_comes_from_the_image_header() {
    let fake = FakeTransport::new();
    let provider = BlueskyProvider::new(
        fake.clone(),
        BlueskyCredentials::new("bot.example", "app-password-1234"),
    );
    let outcome = provider
        .publish_images(
            &[
                ImageInput::new("a.png", png_with_dims(800, 600)),
                ImageInput::new("b.jpg", jpeg_with_dims(1024, 768)),
                // PNG magic but truncated before IHDR: sniff passes,
                // dimensions unparseable, aspectRatio omitted.
                ImageInput::new(
                    "c.png",
                    vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1],
                ),
            ],
            "dims",
        )
        .await;
    assert!(outcome.is_published(), "{outcome:?}");
    let drafts = fake.drafts();
    assert_eq!(
        drafts[0].images[0].aspect_ratio,
        Some(AspectRatio {
            width: 800,
            height: 600
        })
    );
    assert_eq!(
        drafts[0].images[1].aspect_ratio,
        Some(AspectRatio {
            width: 1024,
            height: 768
        })
    );
    assert_eq!(drafts[0].images[2].aspect_ratio, None);
}
