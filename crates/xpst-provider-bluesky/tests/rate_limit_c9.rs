//! C9 wire tests: Bluesky C-09 rate-limit classification + shared
//! sessions, H-06 ExpiredToken recovery, M-05 suspension/factor
//! codes, M-02 image/facet/rkey hardening (FakeTransport only).

use xpst_provider_bluesky::fake::{Call, FakeTransport};
use xpst_provider_bluesky::{
    AuthFailure, BlueskyCredentials, BlueskyProvider, FailureCode, ImageInput, PublishOutcome,
    ReadbackState, RefusalCode, TransportError,
};

fn provider(fake: FakeTransport) -> BlueskyProvider<FakeTransport> {
    BlueskyProvider::new(fake, BlueskyCredentials::new("handle.test", "pw"))
}

fn expired() -> TransportError {
    TransportError::Unauthorized {
        detail: "putRecord answered HTTP 401 (ExpiredToken: token expired)".to_owned(),
    }
}

fn count(fake: &FakeTransport, nsid: &str) -> usize {
    fake.calls().iter().filter(|c| c.nsid() == nsid).count()
}

#[tokio::test]
async fn create_session_429_is_rate_limited_not_retryable_network() {
    let fake = FakeTransport::new();
    fake.fail_session(TransportError::RateLimited {
        retry_after_s: Some(900),
        detail: "createSession answered HTTP 429 (RateLimitExceeded: slow down)".to_owned(),
    });
    let outcome = provider(fake).publish_text("hello").await;
    let PublishOutcome::Failed {
        code,
        retryable,
        retry_after_ms,
        ..
    } = outcome
    else {
        panic!("expected Failed, got {outcome:?}");
    };
    assert_eq!(code, FailureCode::RateLimited);
    assert!(!retryable, "a createSession 429 must never loop");
    assert_eq!(retry_after_ms, Some(900_000));
}

#[tokio::test]
async fn authenticate_reports_rate_limited_with_parsed_wait() {
    let fake = FakeTransport::new();
    fake.fail_session(TransportError::RateLimited {
        retry_after_s: Some(42),
        detail: "RateLimitExceeded".to_owned(),
    });
    let failure = provider(fake).authenticate().await.unwrap_err();
    assert!(
        matches!(
            failure,
            AuthFailure::RateLimited {
                retry_after_s: Some(42),
                ..
            }
        ),
        "{failure:?}"
    );
}

#[tokio::test]
async fn cloned_provider_shares_the_session() {
    let fake = FakeTransport::new();
    let first = provider(fake.clone());
    let second = first.clone();
    assert!(first.publish_text("one").await.is_published());
    assert!(second.publish_text("two").await.is_published());
    assert_eq!(
        count(&fake, "com.atproto.server.createSession"),
        1,
        "a clone must reuse the shared session, not log in again"
    );
}

#[tokio::test]
async fn expired_token_on_publish_refreshes_once_and_retries() {
    let fake = FakeTransport::new();
    fake.fail_create_once(expired());
    let outcome = provider(fake.clone()).publish_text("hello").await;
    assert!(outcome.is_published(), "{outcome:?}");
    assert_eq!(count(&fake, "com.atproto.server.refreshSession"), 1);
    assert_eq!(count(&fake, "com.atproto.repo.putRecord"), 2);
    assert_eq!(count(&fake, "com.atproto.server.createSession"), 1);
}

#[tokio::test]
async fn expired_refresh_falls_back_to_one_create_session() {
    let fake = FakeTransport::new();
    fake.fail_create_once(expired());
    fake.fail_refresh(TransportError::Unauthorized {
        detail: "refreshSession answered HTTP 401 (ExpiredToken: token expired)".to_owned(),
    });
    let outcome = provider(fake.clone()).publish_text("hello").await;
    assert!(outcome.is_published(), "{outcome:?}");
    assert_eq!(count(&fake, "com.atproto.server.refreshSession"), 1);
    assert_eq!(
        count(&fake, "com.atproto.server.createSession"),
        2,
        "initial login + exactly one fallback login"
    );
    assert_eq!(count(&fake, "com.atproto.repo.putRecord"), 2);
}

#[tokio::test]
async fn expired_token_on_readback_and_delete_recovers_once() {
    let fake = FakeTransport::new();
    let prov = provider(fake.clone());
    let published = prov.publish_text("hello").await;
    let uri = published.uri().expect("uri").to_owned();

    fake.fail_get_once(TransportError::Unauthorized {
        detail: "getRecord answered HTTP 401 (ExpiredToken: token expired)".to_owned(),
    });
    let readback = prov.readback(&uri).await;
    assert_eq!(readback.state, ReadbackState::Verified, "{readback:?}");

    fake.fail_delete_once(TransportError::Unauthorized {
        detail: "deleteRecord answered HTTP 401 (ExpiredToken: token expired)".to_owned(),
    });
    let delete = prov.delete(&uri).await;
    assert!(delete.is_deleted(), "{delete:?}");
    assert_eq!(count(&fake, "com.atproto.server.refreshSession"), 2);
    assert_eq!(count(&fake, "com.atproto.server.createSession"), 1);
}

#[tokio::test]
async fn a_429_on_write_never_triggers_session_recovery() {
    let fake = FakeTransport::new();
    fake.fail_create(TransportError::RateLimited {
        retry_after_s: Some(60),
        detail: "RateLimitExceeded".to_owned(),
    });
    let outcome = provider(fake.clone()).publish_text("hello").await;
    assert!(matches!(
        outcome,
        PublishOutcome::Failed {
            code: FailureCode::RateLimited,
            ..
        }
    ));
    assert_eq!(count(&fake, "com.atproto.server.refreshSession"), 0);
    assert_eq!(count(&fake, "com.atproto.repo.putRecord"), 1);
}

#[tokio::test]
async fn account_takedown_is_permanent_and_factor_token_needs_app_password() {
    let fake = FakeTransport::new();
    fake.fail_session(TransportError::AccountSuspended {
        detail: "createSession answered HTTP 403 (AccountTakedown: taken down)".to_owned(),
    });
    let failure = provider(fake).authenticate().await.unwrap_err();
    assert!(
        matches!(
            failure,
            AuthFailure::Unavailable {
                retryable: false,
                ..
            }
        ),
        "{failure:?}"
    );
    assert!(failure.detail().contains("ACCOUNT_SUSPENDED"));

    let fake = FakeTransport::new();
    fake.fail_session(TransportError::Unauthorized {
        detail: "createSession answered HTTP 400 (AuthFactorTokenRequired: token required)"
            .to_owned(),
    });
    let failure = provider(fake).authenticate().await.unwrap_err();
    assert!(
        matches!(failure, AuthFailure::NeedsReauth { .. }),
        "{failure:?}"
    );
    assert!(
        failure.detail().contains("dedicated app password"),
        "{}",
        failure.detail()
    );
}

#[tokio::test]
async fn empty_and_magic_contradicting_images_refuse_before_network() {
    let fake = FakeTransport::new();
    let prov = provider(fake.clone());
    let outcome = prov
        .publish_images(&[ImageInput::new("x.png", Vec::new())], "cap")
        .await;
    assert!(
        matches!(outcome, PublishOutcome::Refused(ref r) if r.code == RefusalCode::EmptyImage),
        "{outcome:?}"
    );
    // JPEG magic bytes under a .png name: a contradiction, refused.
    let jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4];
    let outcome = prov
        .publish_images(&[ImageInput::new("x.png", jpeg)], "cap")
        .await;
    assert!(
        matches!(outcome, PublishOutcome::Refused(ref r) if r.code == RefusalCode::ImageUnsupportedType),
        "{outcome:?}"
    );
    assert_eq!(
        fake.call_count(),
        0,
        "refusals happen before any network call"
    );
}

#[test]
fn rate_limit_meta_takes_the_longer_wait() {
    let meta = xpst_provider_bluesky::RateLimitMeta {
        retry_after_s: Some(30),
        reset_epoch_s: Some(1_700_000_120),
        remaining: Some(0),
        limit: Some(300),
    };
    assert_eq!(meta.retry_after_seconds(1_700_000_000), Some(120));
    let past = xpst_provider_bluesky::RateLimitMeta {
        retry_after_s: None,
        reset_epoch_s: Some(1_699_999_000),
        remaining: None,
        limit: None,
    };
    assert_eq!(past.retry_after_seconds(1_700_000_000), Some(0));
}

#[test]
fn facets_keep_balanced_parens_and_drop_glued_emoji() {
    let facets = xpst_provider_bluesky::facets::link_facets(
        "see https://en.wikipedia.org/wiki/Rust_(programming_language) and https://example.com\u{1F525} ok",
    );
    assert_eq!(facets.len(), 2, "{facets:?}");
    assert_eq!(
        facets[0].uri,
        "https://en.wikipedia.org/wiki/Rust_(programming_language)"
    );
    assert_eq!(facets[1].uri, "https://example.com");
    // A scheme glued to a word is not a link.
    assert!(xpst_provider_bluesky::facets::link_facets("foohttps://bar.com").is_empty());
}

#[test]
fn derived_tids_are_never_future_dated() {
    // Decode the TID: word = (ts_us << 10) | clock_id, base32-sortable.
    const ALPHA: &[u8] = b"234567abcdefghijklmnopqrstuvwxyz";
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64;
    for parts in [&["a"][..], &["hello", "world"][..], &["x"][..]] {
        let tid = xpst_provider_bluesky::tid_from_parts(parts);
        let mut word: u64 = 0;
        for b in tid.bytes() {
            word = word * 32 + ALPHA.iter().position(|&c| c == b).unwrap() as u64;
        }
        let ts_us = word >> 10;
        assert!(ts_us >= 1_577_836_800_000_000, "{tid} predates the window");
        assert!(
            ts_us <= now_us,
            "{tid} is future-dated: ts {ts_us} > now {now_us}"
        );
    }
}

#[tokio::test]
async fn invalid_record_key_refuses_readback_before_auth() {
    let fake = FakeTransport::new();
    let prov = provider(fake.clone());
    let readback = prov
        .readback("at://did:plc:xpstfakeaccount/app.bsky.feed.post/bad key")
        .await;
    assert_eq!(readback.state, ReadbackState::SubmittedUnconfirmed);
    assert_eq!(fake.call_count(), 0);
}

#[test]
fn refresh_call_nsid_is_the_refresh_session_nsid() {
    assert_eq!(
        Call::RefreshSession.nsid(),
        "com.atproto.server.refreshSession"
    );
}
