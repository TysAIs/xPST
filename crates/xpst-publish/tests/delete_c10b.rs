//! C10b tests: the surface live-call wiring contract — the confirmation
//! flag rule, the `LiveDeleter` adapter path (fake transport, no live
//! accounts), and `delete_and_settle` settling through the canonical
//! contract.

use std::collections::BTreeMap;
use std::path::PathBuf;

use xpst_publish::delete::{
    confirmation_refusal, delete_and_settle, CanonicalDeleteOutcome, LiveDeleter,
    LocalDeleteOutcome,
};
use xpst_state::{PostedPost, StateManager};

#[test]
fn the_confirmation_flag_refuses_a_live_delete_without_it() {
    assert!(
        confirmation_refusal(false, false).is_some(),
        "a live delete without the flag must be refused"
    );
    assert!(confirmation_refusal(true, false).is_none());
    assert!(
        confirmation_refusal(false, true).is_none(),
        "a dry run contacts nothing and needs no confirmation"
    );
}

/// A deleter that answers from a script, standing in for any adapter.
struct ScriptedDeleter(CanonicalDeleteOutcome);

#[async_trait::async_trait]
impl LiveDeleter for ScriptedDeleter {
    async fn delete_post(&self, _post_id: &str) -> CanonicalDeleteOutcome {
        self.0.clone()
    }
}

fn temp_manager(tag: &str) -> (PathBuf, StateManager) {
    let dir = std::env::temp_dir().join(format!("xpst-c10b-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let manager = StateManager::open(&dir).unwrap();
    (dir, manager)
}

fn seed(manager: &mut StateManager) {
    let mut posted = BTreeMap::new();
    posted.insert(
        "bluesky".to_owned(),
        PostedPost::new(
            "at://did:plc:xpstfakeaccount/app.bsky.feed.post/3kpost1",
            "https://bsky.app/profile/bot.example/post/3kpost1",
        ),
    );
    manager
        .record_published_post(
            "tiktok:111",
            "https://example.invalid/src",
            "local",
            &posted,
            "",
            None,
        )
        .unwrap();
}

#[tokio::test]
async fn delete_and_settle_tombstones_a_confirmed_delete() {
    let (dir, mut manager) = temp_manager("deleted");
    seed(&mut manager);
    let deleter = ScriptedDeleter(CanonicalDeleteOutcome::Deleted {
        already_absent: false,
    });
    let (outcome, local) = delete_and_settle(
        &deleter,
        &mut manager,
        "tiktok:111",
        "bluesky",
        "at://did:plc:xpstfakeaccount/app.bsky.feed.post/3kpost1",
    )
    .await
    .unwrap();
    assert!(outcome.is_deleted());
    assert_eq!(local, LocalDeleteOutcome::Tombstoned);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn delete_and_settle_marks_pending_and_never_tombstones_an_unconfirmed_delete() {
    let (dir, mut manager) = temp_manager("pending");
    seed(&mut manager);
    let deleter = ScriptedDeleter(CanonicalDeleteOutcome::Unconfirmed {
        detail: "the answer was lost".to_owned(),
        retry_after_ms: Some(5_000),
    });
    let (outcome, local) = delete_and_settle(
        &deleter,
        &mut manager,
        "tiktok:111",
        "bluesky",
        "at://did:plc:xpstfakeaccount/app.bsky.feed.post/3kpost1",
    )
    .await
    .unwrap();
    assert!(!outcome.is_deleted());
    assert_eq!(local, LocalDeleteOutcome::MarkedPending);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The real adapter path, against the provider's fake transport: a
/// `BlueskyPublisher` behind the `LiveDeleter` trait deletes its own
/// repo's post and refuses a foreign repo with zero delete calls.
#[tokio::test]
async fn the_bluesky_adapter_deletes_through_the_live_deleter_trait() {
    use xpst_provider_bluesky::fake::{Call, FakeTransport};
    use xpst_provider_bluesky::BlueskyCredentials;

    let fake = FakeTransport::new();
    fake.seed_post("at://did:plc:xpstfakeaccount/app.bsky.feed.post/3kpost1");
    let publisher = xpst_publish::BlueskyPublisher::with_transport(
        fake,
        BlueskyCredentials::new("bot.example", "app-password-1234"),
    );
    let outcome = publisher
        .delete_post("at://did:plc:xpstfakeaccount/app.bsky.feed.post/3kpost1")
        .await;
    assert_eq!(
        outcome,
        CanonicalDeleteOutcome::Deleted {
            already_absent: false
        }
    );
    let delete_calls = publisher
        .transport()
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::DeletePost { .. }))
        .count();
    assert_eq!(delete_calls, 1);

    let fake = FakeTransport::new();
    let publisher = xpst_publish::BlueskyPublisher::with_transport(
        fake,
        BlueskyCredentials::new("bot.example", "app-password-1234"),
    );
    let outcome = publisher
        .delete_post("at://did:plc:someoneelse/app.bsky.feed.post/3kpost1")
        .await;
    assert!(matches!(
        outcome,
        CanonicalDeleteOutcome::Refused {
            reason: xpst_publish::DeleteRefusal::NotOwner,
            ..
        }
    ));
    let delete_calls = publisher
        .transport()
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::DeletePost { .. }))
        .count();
    assert_eq!(delete_calls, 0, "a foreign repo must see zero delete calls");
}
