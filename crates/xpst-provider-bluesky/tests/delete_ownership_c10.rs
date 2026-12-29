//! C10 wire tests: the Bluesky repo-ownership guard (part-delete 6.2).
//! A delete naming another account's repo is `Refused` (NotOwner) with
//! ZERO delete calls; the session exchange is the only traffic.

use xpst_provider_bluesky::fake::{Call, FakeTransport};
use xpst_provider_bluesky::{BlueskyCredentials, BlueskyProvider, DeleteOutcome};

fn provider(fake: FakeTransport) -> BlueskyProvider<FakeTransport> {
    BlueskyProvider::new(
        fake,
        BlueskyCredentials::new("bot.example", "app-password-1234"),
    )
}

fn delete_calls(provider: &BlueskyProvider<FakeTransport>) -> usize {
    provider
        .transport()
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::DeletePost { .. }))
        .count()
}

#[tokio::test]
async fn a_foreign_did_is_refused_not_owner_with_zero_delete_calls() {
    let fake = FakeTransport::new();
    let provider = provider(fake);
    let report = provider
        .delete("at://did:plc:someoneelse/app.bsky.feed.post/3kpost1")
        .await;
    assert_eq!(report.outcome, DeleteOutcome::Refused);
    assert!(
        report
            .detail
            .as_deref()
            .is_some_and(|d| d.starts_with("NotOwner")),
        "detail must name NotOwner, got {:?}",
        report.detail
    );
    assert_eq!(delete_calls(&provider), 0, "no delete call may be sent");
}

#[tokio::test]
async fn a_foreign_handle_is_refused_not_owner_with_zero_delete_calls() {
    let fake = FakeTransport::new();
    let provider = provider(fake);
    let report = provider
        .delete("at://other.example/app.bsky.feed.post/3kpost1")
        .await;
    assert_eq!(report.outcome, DeleteOutcome::Refused);
    assert_eq!(delete_calls(&provider), 0);
}

#[tokio::test]
async fn the_own_repo_still_deletes() {
    let fake = FakeTransport::new();
    fake.seed_post("at://did:plc:xpstfakeaccount/app.bsky.feed.post/3kpost1");
    let provider = provider(fake);
    let report = provider
        .delete("at://did:plc:xpstfakeaccount/app.bsky.feed.post/3kpost1")
        .await;
    assert_eq!(report.outcome, DeleteOutcome::Deleted);
    assert_eq!(delete_calls(&provider), 1);
}
