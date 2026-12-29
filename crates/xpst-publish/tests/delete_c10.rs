//! C10 tests: canonical delete-outcome mapping for all four providers and
//! the local-record settle rule (platform outcome and local outcome are
//! reported separately; only a confirmed delete — or a platform that can
//! never delete — tombstones).

use std::collections::BTreeMap;
use std::path::PathBuf;

use xpst_publish::delete::{
    from_bluesky, from_instagram, from_x, from_youtube, settle_local, CanonicalDeleteOutcome,
    DeleteRefusal, LocalDeleteOutcome,
};
use xpst_state::{PostedPost, StateManager};

#[test]
fn youtube_and_x_map_onto_the_canonical_contract() {
    assert_eq!(
        from_youtube(xpst_provider_youtube::DeleteOutcome::Deleted {
            already_absent: true
        }),
        CanonicalDeleteOutcome::Deleted {
            already_absent: true
        }
    );
    assert_eq!(
        from_x(xpst_provider_x::DeleteOutcome::Pending {
            detail: "throttled".to_owned(),
            retry_after_ms: Some(42_000),
        }),
        CanonicalDeleteOutcome::Unconfirmed {
            detail: "throttled".to_owned(),
            retry_after_ms: Some(42_000),
        },
        "the C-09 window must survive the canonical translation"
    );
}

#[test]
fn instagram_unsupported_maps_to_refused_unsupported_by_platform() {
    let outcome = from_instagram(xpst_provider_instagram::unsupported_delete());
    assert_eq!(
        outcome,
        CanonicalDeleteOutcome::Refused {
            reason: DeleteRefusal::UnsupportedByPlatform,
            detail: xpst_provider_instagram::UNSUPPORTED_DELETE_MESSAGE.to_owned(),
        }
    );
    assert_eq!(
        outcome.to_contract(),
        xpst_provider::DeleteOutcome::Unsupported
    );
}

#[test]
fn bluesky_refusals_split_not_owner_from_wrong_collection() {
    let not_owner = from_bluesky(xpst_provider_bluesky::DeleteReport {
        outcome: xpst_provider_bluesky::DeleteOutcome::Refused,
        post_uri: "at://did:plc:other/app.bsky.feed.post/3k".to_owned(),
        detail: Some("NotOwner: foreign repo".to_owned()),
    });
    assert!(matches!(
        not_owner,
        CanonicalDeleteOutcome::Refused {
            reason: DeleteRefusal::NotOwner,
            ..
        }
    ));
    let wrong_collection = from_bluesky(xpst_provider_bluesky::DeleteReport {
        outcome: xpst_provider_bluesky::DeleteOutcome::Refused,
        post_uri: "at://did:plc:me/app.bsky.actor.profile/self".to_owned(),
        detail: Some("refused: not a post record".to_owned()),
    });
    assert!(matches!(
        wrong_collection,
        CanonicalDeleteOutcome::Refused {
            reason: DeleteRefusal::NotAPostRecord,
            ..
        }
    ));
}

fn temp_manager(tag: &str) -> (PathBuf, StateManager) {
    let dir = std::env::temp_dir().join(format!("xpst-c10-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let manager = StateManager::open(&dir).unwrap();
    (dir, manager)
}

fn seed(manager: &mut StateManager) {
    let mut posted = BTreeMap::new();
    posted.insert(
        "instagram".to_owned(),
        PostedPost::new("1789", "https://example.invalid/p/1789"),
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
    manager
        .mark_cross_posted(
            "tiktok:111",
            "instagram",
            "1789",
            "https://example.invalid/p/1789",
            "",
            None,
        )
        .unwrap();
}

#[test]
fn a_confirmed_delete_tombstones_and_clears_the_mirror() {
    let (dir, mut manager) = temp_manager("deleted");
    seed(&mut manager);
    let local = settle_local(
        &mut manager,
        "tiktok:111",
        "instagram",
        &CanonicalDeleteOutcome::Deleted {
            already_absent: false,
        },
    )
    .unwrap();
    assert_eq!(local, LocalDeleteOutcome::Tombstoned);
    assert!(!manager
        .is_fully_cross_posted("tiktok:111", &["instagram"])
        .unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn instagram_unsupported_tombstones_locally_while_the_platform_outcome_stays_refused() {
    let (dir, mut manager) = temp_manager("unsupported");
    seed(&mut manager);
    let outcome = from_instagram(xpst_provider_instagram::unsupported_delete());
    let local = settle_local(&mut manager, "tiktok:111", "instagram", &outcome).unwrap();
    assert_eq!(local, LocalDeleteOutcome::Tombstoned);
    assert!(!manager
        .is_fully_cross_posted("tiktok:111", &["instagram"])
        .unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_unconfirmed_delete_marks_pending_and_never_tombstones() {
    let (dir, mut manager) = temp_manager("pending");
    seed(&mut manager);
    let local = settle_local(
        &mut manager,
        "tiktok:111",
        "instagram",
        &CanonicalDeleteOutcome::Unconfirmed {
            detail: "5xx".to_owned(),
            retry_after_ms: None,
        },
    )
    .unwrap();
    assert_eq!(local, LocalDeleteOutcome::MarkedPending);
    assert!(manager
        .is_fully_cross_posted("tiktok:111", &["instagram"])
        .unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_not_owner_refusal_leaves_the_local_record_untouched() {
    let (dir, mut manager) = temp_manager("notowner");
    seed(&mut manager);
    let local = settle_local(
        &mut manager,
        "tiktok:111",
        "instagram",
        &CanonicalDeleteOutcome::Refused {
            reason: DeleteRefusal::NotOwner,
            detail: "NotOwner".to_owned(),
        },
    )
    .unwrap();
    assert_eq!(local, LocalDeleteOutcome::Untouched);
    let _ = std::fs::remove_dir_all(dir);
}
