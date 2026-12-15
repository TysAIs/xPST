//! Chunk C7 wire tests: Bluesky readback exposure (full `cid`/`handle`/
//! `rkey`, `H-03`) and the delete collection guard (`H-15`), against the
//! in-memory `FakeTransport` only — no sockets, no live PDS.
//!
//! The honesty rules under test: a guarded delete is `Refused` with
//! ZERO transport calls (not even the session exchange); a delete the
//! PDS answers `NotFound` for (its HTTP 404 / `RecordNotFound` shape)
//! settles `Deleted`; every other failure settles `Pending`, never
//! `Deleted`.

use xpst_provider_bluesky::fake::{FakeTransport, FAKE_HANDLE};
use xpst_provider_bluesky::{
    BlueskyCredentials, BlueskyProvider, DeleteOutcome, ReadbackState, TransportError,
};

const POST_URI: &str = "at://did:plc:xpstfakeaccount/app.bsky.feed.post/3kpost1";
const UNKNOWN_URI: &str = "at://did:plc:xpstfakeaccount/app.bsky.feed.post/3knothere";

fn provider(fake: FakeTransport) -> BlueskyProvider<FakeTransport> {
    BlueskyProvider::new(
        fake,
        BlueskyCredentials::new("bot.example", "app-password-1234"),
    )
}

#[tokio::test]
async fn a_verified_readback_carries_the_full_cid_handle_and_rkey() {
    let fake = FakeTransport::new();
    fake.seed_post(POST_URI);
    let provider = provider(fake);

    let readback = provider.readback(POST_URI).await;

    assert_eq!(readback.state, ReadbackState::Verified);
    assert_eq!(readback.cid.as_deref(), Some("bafyreiseeded"));
    assert_eq!(readback.handle.as_deref(), Some(FAKE_HANDLE));
    assert_eq!(readback.rkey.as_deref(), Some("3kpost1"));
}

#[tokio::test]
async fn a_published_post_reads_back_with_its_own_cid() {
    let fake = FakeTransport::new();
    let provider = provider(fake);
    let outcome = provider.publish_text("full readback please").await;
    let post = match &outcome {
        xpst_provider_bluesky::PublishOutcome::Published(post) => post.clone(),
        other => panic!("expected a publish, got {other:?}"),
    };

    let readback = provider.readback(&post.uri).await;

    assert_eq!(readback.state, ReadbackState::Verified);
    assert_eq!(readback.cid.as_deref(), Some(post.cid.as_str()));
    assert_eq!(readback.handle.as_deref(), Some(FAKE_HANDLE));
    assert_eq!(
        readback.rkey.as_deref(),
        post.uri.rsplit('/').next(),
        "the rkey is the URI's last segment"
    );
}

#[tokio::test]
async fn a_not_found_readback_carries_handle_and_rkey_but_no_cid() {
    let fake = FakeTransport::new();
    let provider = provider(fake);

    let readback = provider.readback(UNKNOWN_URI).await;

    assert_eq!(readback.state, ReadbackState::NotFound);
    assert_eq!(readback.cid, None, "no record, no cid");
    assert_eq!(readback.handle.as_deref(), Some(FAKE_HANDLE));
    assert_eq!(readback.rkey.as_deref(), Some("3knothere"));
}

#[tokio::test]
async fn an_unparseable_uri_readback_carries_no_metadata_and_makes_no_calls() {
    let fake = FakeTransport::new();
    let provider = provider(fake);

    let readback = provider
        .readback("https://bsky.app/profile/x/post/3kfake1")
        .await;

    assert_eq!(readback.state, ReadbackState::SubmittedUnconfirmed);
    assert_eq!(readback.cid, None);
    assert_eq!(readback.handle, None);
    assert_eq!(readback.rkey, None);
    assert_eq!(provider.transport().call_count(), 0);
}

#[tokio::test]
async fn deleting_a_profile_record_is_refused_with_zero_network_calls() {
    let fake = FakeTransport::new();
    let provider = provider(fake);

    let report = provider
        .delete("at://did:plc:xpstfakeaccount/app.bsky.actor.profile/self")
        .await;

    assert_eq!(report.outcome, DeleteOutcome::Refused);
    assert!(!report.is_deleted());
    assert!(
        report
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("app.bsky.actor.profile"),
        "{:?}",
        report.detail
    );
    assert_eq!(
        provider.transport().call_count(),
        0,
        "the guard fires before the session exchange"
    );
}

#[tokio::test]
async fn deleting_a_follow_record_is_refused_with_zero_network_calls() {
    let fake = FakeTransport::new();
    let provider = provider(fake);

    let report = provider
        .delete("at://did:plc:xpstfakeaccount/app.bsky.graph.follow/3kfol1")
        .await;

    assert_eq!(report.outcome, DeleteOutcome::Refused);
    assert_eq!(provider.transport().call_count(), 0);
}

#[tokio::test]
async fn deleting_a_like_record_is_refused_with_zero_network_calls() {
    let fake = FakeTransport::new();
    let provider = provider(fake);

    let report = provider
        .delete("at://did:plc:xpstfakeaccount/app.bsky.feed.like/3klike1")
        .await;

    assert_eq!(report.outcome, DeleteOutcome::Refused);
    assert_eq!(provider.transport().call_count(), 0);
}

#[tokio::test]
async fn deleting_a_post_record_passes_the_guard_and_deletes() {
    let fake = FakeTransport::new();
    fake.seed_post(POST_URI);
    let provider = provider(fake);

    let report = provider.delete(POST_URI).await;

    assert_eq!(report.outcome, DeleteOutcome::Deleted);
    assert!(report.is_deleted());
    assert!(!provider.transport().has_post(POST_URI));
}

#[tokio::test]
async fn deleting_an_absent_post_is_deleted_not_pending() {
    // The fake answers NotFound for a missing record — the transport
    // shape an HTTP 404 / RecordNotFound takes after classification.
    let fake = FakeTransport::new();
    let provider = provider(fake);

    let report = provider.delete(UNKNOWN_URI).await;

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
async fn a_delete_that_fails_in_transit_is_pending_never_deleted() {
    let fake = FakeTransport::new();
    fake.seed_post(POST_URI);
    fake.fail_delete(TransportError::Network {
        detail: "connection reset after the request was written".to_owned(),
    });
    let provider = provider(fake);

    let report = provider.delete(POST_URI).await;

    assert_eq!(report.outcome, DeleteOutcome::Pending);
    assert!(!report.is_deleted());
    assert!(
        provider.transport().has_post(POST_URI),
        "an unconfirmed delete leaves the record alone"
    );
}
