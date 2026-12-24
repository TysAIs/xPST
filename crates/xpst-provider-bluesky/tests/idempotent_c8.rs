//! Chunk C8 (`C-11`): Bluesky idempotent writes.
//!
//! The provider's write is `com.atproto.repo.putRecord`, an upsert at a
//! client-chosen `rkey`. The fake models a real PDS: strict
//! `createRecord` at an existing `rkey` is a 400 `RecordAlreadyExists`,
//! while a same-`rkey` `putRecord` retry succeeds idempotently — one
//! record, never two, never a conflict error. A strict custom PDS that
//! still answers a put with the 400 conflict settles through the
//! getRecord-verify fallback: `Published` only when the stored record
//! matches the retried draft.

use xpst_provider_bluesky::fake::FakeTransport;
use xpst_provider_bluesky::transport::{BlueskyTransport, PostDraft};
use xpst_provider_bluesky::{
    BlueskyCredentials, BlueskyProvider, PublishOutcome, ReadbackState, TransportError,
};

const TID: &str = "3jzfcijpj2z2a";

fn provider(fake: FakeTransport) -> BlueskyProvider<FakeTransport> {
    BlueskyProvider::new(
        fake,
        BlueskyCredentials::new("bot.example", "app-password-1234"),
    )
}

fn put_calls(provider: &BlueskyProvider<FakeTransport>) -> usize {
    provider
        .transport()
        .calls()
        .into_iter()
        .filter(|call| call.nsid() == "com.atproto.repo.putRecord")
        .count()
}

fn draft(text: &str) -> PostDraft {
    PostDraft {
        text: text.to_owned(),
        created_at: "2026-11-17T12:00:00.000Z".to_owned(),
        images: Vec::new(),
        facets: Vec::new(),
        tag_facets: Vec::new(),
        rkey: TID.to_owned(),
    }
}

#[tokio::test]
async fn same_rkey_retry_is_a_put_upsert_not_a_second_post() {
    let fake = FakeTransport::new();
    let provider = provider(fake);

    let first = provider.publish_text("the same words").await;
    let second = provider.publish_text("the same words").await;

    let PublishOutcome::Published(first) = first else {
        panic!("expected a published post, got {first:?}");
    };
    let PublishOutcome::Published(second) = second else {
        panic!("expected the retry to be published, got {second:?}");
    };
    assert_eq!(first.uri, second.uri);
    assert_eq!(provider.transport().record_count(), 1, "one post, not two");
    assert_eq!(put_calls(&provider), 2, "both attempts write via putRecord");
    assert_eq!(
        provider.transport().duplicate_rkey_writes(),
        1,
        "the retry really did re-send at the existing key"
    );
    assert!(
        provider
            .transport()
            .calls()
            .iter()
            .all(|call| call.nsid() != "com.atproto.repo.createRecord"),
        "the provider write path must not use strict createRecord"
    );
}

#[tokio::test]
async fn strict_create_record_rejects_an_existing_rkey_like_a_real_pds() {
    let fake = FakeTransport::new();
    let session = fake
        .create_session("bot.example", "app-password-1234")
        .await
        .expect("session");
    let draft = draft("strict create");

    let created = fake
        .create_post_strict(&session, &draft)
        .await
        .expect("first strict create succeeds");
    let error = fake
        .create_post_strict(&session, &draft)
        .await
        .expect_err("a real PDS rejects createRecord at an existing rkey");
    match &error {
        TransportError::Rejected { status, detail } => {
            assert_eq!(*status, 400);
            assert!(detail.contains("RecordAlreadyExists"), "{detail}");
        }
        other => panic!("expected a 400 RecordAlreadyExists rejection, got {other:?}"),
    }
    assert_eq!(fake.record_count(), 1);

    // The C-11 retry against this strict fake succeeds idempotently:
    // same draft, same key, via putRecord — published, still one record.
    let retried = fake
        .put_post(&session, &draft)
        .await
        .expect("putRecord retry succeeds against the strict fake");
    assert_eq!(retried.uri, created.uri);
    assert_eq!(retried.cid, created.cid);
    assert_eq!(fake.record_count(), 1, "the retry must not append a record");
}

#[tokio::test]
async fn lost_put_response_then_retry_settles_published_with_one_record() {
    let fake = FakeTransport::new();
    fake.lose_create_response(TransportError::Network {
        detail: "connection reset by peer".to_owned(),
    });
    let provider = provider(fake);

    let outcome = provider.publish_text("this one landed").await;
    assert!(
        outcome.is_unconfirmed(),
        "a lost response is unconfirmed, got {outcome:?}"
    );
    let candidate = outcome
        .unconfirmed_ids()
        .expect("unconfirmed names its candidate")
        .first()
        .copied()
        .expect("one candidate")
        .to_owned();

    provider.transport().clear_failures();
    let retry = provider.publish_text("this one landed").await;
    assert!(
        matches!(retry, PublishOutcome::Published(_)),
        "the retry settles Published when the record is on the PDS, got {retry:?}"
    );
    assert_eq!(retry.uri().map(str::to_owned), Some(candidate.clone()));
    assert_eq!(provider.transport().record_count(), 1, "never double-post");

    let readback = provider.readback(&candidate).await;
    assert_eq!(readback.state, ReadbackState::Verified);
}

#[tokio::test]
async fn conflict_pds_retry_with_matching_record_settles_published() {
    let fake = FakeTransport::new();
    let provider = provider(fake);

    let first = provider.publish_text("fallback words").await;
    let PublishOutcome::Published(first) = first else {
        panic!("expected a published post, got {first:?}");
    };

    // A strict custom PDS now answers putRecord at the existing key with
    // a 400 conflict; the stored record matches, so the fallback settles
    // the retry as Published — never Unconfirmed, never a second post.
    provider.transport().put_conflict_on_existing(true);
    let retry = provider.publish_text("fallback words").await;
    let PublishOutcome::Published(retried) = retry else {
        panic!("expected the fallback to settle Published, got {retry:?}");
    };
    assert_eq!(retried.uri, first.uri);
    assert_eq!(provider.transport().record_count(), 1);
}

#[tokio::test]
async fn conflict_pds_mismatch_is_not_claimed_as_published() {
    let fake = FakeTransport::new();
    let provider = provider(fake);

    let first = provider.publish_text_with_rkey("first words", TID).await;
    let PublishOutcome::Published(first) = first else {
        panic!("expected a published post, got {first:?}");
    };

    provider.transport().put_conflict_on_existing(true);
    let second = provider
        .publish_text_with_rkey("different words", TID)
        .await;
    assert!(
        matches!(second, PublishOutcome::Failed { .. }),
        "a different post at the same key must not be claimed, got {second:?}"
    );
    assert_eq!(provider.transport().record_count(), 1);

    // The stored record is still the first post, untouched.
    let readback = provider.readback(&first.uri).await;
    assert_eq!(readback.state, ReadbackState::Verified);
    assert_eq!(readback.cid.as_deref(), Some(first.cid.as_str()));
}

#[tokio::test]
async fn put_upsert_replaces_at_the_same_rkey() {
    let fake = FakeTransport::new();
    let session = fake
        .create_session("bot.example", "app-password-1234")
        .await
        .expect("session");

    let first = fake
        .put_post(&session, &draft("version one"))
        .await
        .expect("put");
    let second = fake
        .put_post(&session, &draft("version two"))
        .await
        .expect("upsert at the same key succeeds");
    assert_eq!(first.uri, second.uri);
    assert_ne!(first.cid, second.cid, "new content, new CID, same record");
    assert_eq!(fake.record_count(), 1);
}
