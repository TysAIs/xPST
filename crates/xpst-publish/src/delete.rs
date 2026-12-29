//! Shared delete orchestration (C10, C-16/H-15).
//!
//! Every provider crate grew its own delete outcome type during C2/C4/C6/C7.
//! This module is the one place they are translated onto the canonical
//! contract (part-delete section 1): `Deleted { already_absent }`,
//! `Refused { reason }`, or `Unconfirmed { detail, retry_after_ms }` — and the
//! one place a platform outcome settles the local record, so the platform
//! outcome and the local outcome are always reported separately and a delete
//! the platform did not confirm never tombstones the record as gone.
//!
//! The live guard and the confirmation flag live on the surfaces (CLI, MCP,
//! HTTP API); the guard decision itself stays there. What C10b adds below
//! is the missing credential-to-adapter half: [`LiveDeleter`], the one
//! delete call every surface makes, implemented by each publish adapter
//! and built from the credential store by
//! [`crate::live::build_live_deleter`].

use xpst_state::StateManager;

/// Why a delete was refused before (or without) any platform delete call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteRefusal {
    /// The platform's API does not support programmatic deletion
    /// (Instagram, H-15).
    UnsupportedByPlatform,
    /// The target record belongs to a different account than the
    /// authenticated one (Bluesky repo-ownership guard, part-delete 6.2).
    NotOwner,
    /// The target is not a deletable post record (Bluesky collection guard).
    NotAPostRecord,
    /// Any other refusal, in the provider's words.
    Other(String),
}

/// The canonical delete outcome every surface reports (part-delete section 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalDeleteOutcome {
    /// The platform confirmed the post is gone. `already_absent` is the
    /// 404 / not-found case: the delete is settled, and the post was
    /// already gone before it.
    Deleted { already_absent: bool },
    /// Refused, with zero platform delete calls made.
    Refused {
        reason: DeleteRefusal,
        detail: String,
    },
    /// The delete could not be confirmed. The post may still be live, so
    /// the local record must not be tombstoned as gone.
    Unconfirmed {
        detail: String,
        retry_after_ms: Option<i64>,
    },
}

impl CanonicalDeleteOutcome {
    /// Whether the platform side is settled as gone.
    #[must_use]
    pub const fn is_deleted(&self) -> bool {
        matches!(self, Self::Deleted { .. })
    }

    /// Onto the `xpst-provider` contract outcome: a confirmed delete is
    /// `Deleted`, an unsupported platform is `Unsupported`, and everything
    /// else is `Pending` (nothing is confirmed gone).
    #[must_use]
    pub fn to_contract(&self) -> xpst_provider::DeleteOutcome {
        match self {
            Self::Deleted { .. } => xpst_provider::DeleteOutcome::Deleted,
            Self::Refused {
                reason: DeleteRefusal::UnsupportedByPlatform,
                ..
            } => xpst_provider::DeleteOutcome::Unsupported,
            Self::Refused { .. } | Self::Unconfirmed { .. } => {
                xpst_provider::DeleteOutcome::Pending
            }
        }
    }
}

/// YouTube provider outcome onto the canonical contract.
#[must_use]
pub fn from_youtube(outcome: xpst_provider_youtube::DeleteOutcome) -> CanonicalDeleteOutcome {
    match outcome {
        xpst_provider_youtube::DeleteOutcome::Deleted { already_absent } => {
            CanonicalDeleteOutcome::Deleted { already_absent }
        }
        xpst_provider_youtube::DeleteOutcome::Pending { detail } => {
            CanonicalDeleteOutcome::Unconfirmed {
                detail,
                retry_after_ms: None,
            }
        }
    }
}

/// X provider outcome onto the canonical contract; the C-09 rate-limit
/// window rides on `Unconfirmed` instead of being dropped.
#[must_use]
pub fn from_x(outcome: xpst_provider_x::DeleteOutcome) -> CanonicalDeleteOutcome {
    match outcome {
        xpst_provider_x::DeleteOutcome::Deleted { already_absent } => {
            CanonicalDeleteOutcome::Deleted { already_absent }
        }
        xpst_provider_x::DeleteOutcome::Pending {
            detail,
            retry_after_ms,
        } => CanonicalDeleteOutcome::Unconfirmed {
            detail,
            retry_after_ms,
        },
    }
}

/// Instagram provider outcome onto the canonical contract: the honest
/// `Unsupported` (H-15) is a refusal, `UnsupportedByPlatform` — never a
/// pending delete, because no delete was or could be attempted.
#[must_use]
pub fn from_instagram(outcome: xpst_provider_instagram::DeleteOutcome) -> CanonicalDeleteOutcome {
    match outcome {
        xpst_provider_instagram::DeleteOutcome::Unsupported { detail } => {
            CanonicalDeleteOutcome::Refused {
                reason: DeleteRefusal::UnsupportedByPlatform,
                detail,
            }
        }
    }
}

/// Bluesky provider report onto the canonical contract. A provider
/// `Refused` carries its reason in the report detail: the `NotOwner`
/// prefix written by the repo-ownership guard, anything else is the
/// collection guard.
#[must_use]
pub fn from_bluesky(report: xpst_provider_bluesky::DeleteReport) -> CanonicalDeleteOutcome {
    let detail = report.detail.unwrap_or_default();
    match report.outcome {
        xpst_provider_bluesky::DeleteOutcome::Deleted => CanonicalDeleteOutcome::Deleted {
            already_absent: false,
        },
        xpst_provider_bluesky::DeleteOutcome::Refused => CanonicalDeleteOutcome::Refused {
            reason: if detail.starts_with("NotOwner") {
                DeleteRefusal::NotOwner
            } else {
                DeleteRefusal::NotAPostRecord
            },
            detail,
        },
        xpst_provider_bluesky::DeleteOutcome::Pending => CanonicalDeleteOutcome::Unconfirmed {
            detail,
            retry_after_ms: None,
        },
    }
}

/// What settling the local record did, reported separately from the
/// platform outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalDeleteOutcome {
    /// The record was tombstoned (and its cross-posted mirror cleared).
    Tombstoned,
    /// The record was soft-hidden only: the platform cannot delete it, so
    /// the post stays live there but is hidden locally.
    SoftHidden,
    /// The record was marked delete-pending: still live, needs a human.
    MarkedPending,
    /// The local record was deliberately left untouched.
    Untouched,
    /// No such destination record existed to settle.
    NoRecord,
}

/// Settle the local record for one destination from the canonical platform
/// outcome (the C10 tombstone rule):
///
/// * `Deleted` → hard tombstone + cross-posted mirror cleanup.
/// * `Refused { UnsupportedByPlatform }` → local tombstone as well: the
///   platform can never delete it, so the local record settles as removed
///   by hand (the H-15 Instagram rule: "local tombstone written separately
///   by orchestration"), while the platform outcome stays `Refused`.
/// * any other `Refused` → untouched: nothing was attempted, nothing settles.
/// * `Unconfirmed` → delete-pending marker; never a tombstone.
pub fn settle_local(
    manager: &mut StateManager,
    video_id: &str,
    platform: &str,
    outcome: &CanonicalDeleteOutcome,
) -> Result<LocalDeleteOutcome, xpst_state::StateError> {
    match outcome {
        CanonicalDeleteOutcome::Deleted { .. } => {
            let settled = manager.record_delete_tombstone(video_id, platform, "deleted", None)?;
            if settled {
                manager.remove_cross_posted_mirror(video_id, platform)?;
                Ok(LocalDeleteOutcome::Tombstoned)
            } else {
                Ok(LocalDeleteOutcome::NoRecord)
            }
        }
        CanonicalDeleteOutcome::Refused {
            reason: DeleteRefusal::UnsupportedByPlatform,
            detail,
        } => {
            let settled = manager.record_delete_tombstone(
                video_id,
                platform,
                "unsupported_by_platform",
                Some(detail),
            )?;
            if settled {
                manager.remove_cross_posted_mirror(video_id, platform)?;
                Ok(LocalDeleteOutcome::Tombstoned)
            } else {
                Ok(LocalDeleteOutcome::NoRecord)
            }
        }
        CanonicalDeleteOutcome::Refused { .. } => Ok(LocalDeleteOutcome::Untouched),
        CanonicalDeleteOutcome::Unconfirmed { detail, .. } => {
            let settled = manager.mark_delete_pending(
                video_id,
                platform,
                "delete_unconfirmed",
                Some(detail),
            )?;
            if settled {
                Ok(LocalDeleteOutcome::MarkedPending)
            } else {
                Ok(LocalDeleteOutcome::NoRecord)
            }
        }
    }
}

// ── C10b: the credential-to-adapter delete path ─────────────────────────

/// The code a surface reports when a live delete arrives without the
/// explicit confirmation flag (C10: "checks LiveGuard + confirmation flag
/// unless --dry-run").
pub const DELETE_CONFIRMATION_REQUIRED: &str = "DELETE_CONFIRMATION_REQUIRED";

/// The code a surface reports when a destination has no credential, so no
/// adapter could be built for it. The local record is left untouched.
pub const DELETE_NOT_CONFIGURED: &str = "DELETE_NOT_CONFIGURED";

/// The explicit-confirmation rule every surface applies (C10b): a live
/// (non-dry-run) delete without the confirmation flag is refused before
/// any adapter is built or any record settles. The salvage/C10 texts name
/// the flag but do not state an opt-out semantic, so the safer reading is
/// chosen: refuse without the flag. A dry run contacts nothing and needs
/// no confirmation. Returns the refusal sentence, or `None` when the call
/// may proceed.
#[must_use]
pub fn confirmation_refusal(confirmed: bool, dry_run: bool) -> Option<&'static str> {
    if dry_run || confirmed {
        None
    } else {
        Some(
            "a live delete needs the explicit confirmation flag (CLI --yes, MCP              confirm=true, API confirm=true); nothing was deleted and the local record              is unchanged",
        )
    }
}

impl CanonicalDeleteOutcome {
    /// The short outcome word the surfaces serve (`deleted` / `refused` /
    /// `pending`).
    #[must_use]
    pub const fn word(&self) -> &'static str {
        match self {
            Self::Deleted { .. } => "deleted",
            Self::Refused { .. } => "refused",
            Self::Unconfirmed { .. } => "pending",
        }
    }

    /// The provider's detail sentence, whichever arm carries it.
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Deleted { .. } => "",
            Self::Refused { detail, .. } | Self::Unconfirmed { detail, .. } => detail,
        }
    }
}

impl LocalDeleteOutcome {
    /// The short local-outcome word the surfaces serve.
    #[must_use]
    pub const fn word(&self) -> &'static str {
        match self {
            Self::Tombstoned => "tombstoned",
            Self::SoftHidden => "soft_hidden",
            Self::MarkedPending => "marked_pending",
            Self::Untouched => "untouched",
            Self::NoRecord => "no_record",
        }
    }
}

/// One live delete call, per destination. Implemented by the four publish
/// adapters; a surface holds a `Box<dyn LiveDeleter>` built from the
/// credential store and never names a provider crate itself.
#[async_trait::async_trait]
pub trait LiveDeleter: Send + Sync {
    /// Delete one known platform post id and report the canonical outcome.
    async fn delete_post(&self, post_id: &str) -> CanonicalDeleteOutcome;
}

#[async_trait::async_trait]
impl<T> LiveDeleter for crate::bluesky::BlueskyPublisher<T>
where
    T: xpst_provider_bluesky::BlueskyTransport + Send + Sync,
{
    async fn delete_post(&self, post_id: &str) -> CanonicalDeleteOutcome {
        from_bluesky(self.delete_known_id(post_id).await)
    }
}

#[async_trait::async_trait]
impl<F, T, E> LiveDeleter for crate::x::XPublisherAdapter<F>
where
    F: Fn() -> Result<T, E> + Send + Sync + 'static,
    T: xpst_provider_x::Transport + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    async fn delete_post(&self, post_id: &str) -> CanonicalDeleteOutcome {
        from_x(self.delete_known_id(post_id).await)
    }
}

#[async_trait::async_trait]
impl<T, C> LiveDeleter for crate::instagram::InstagramPublisherAdapter<T, C>
where
    T: xpst_provider_instagram::Transport + Send + Sync,
    C: xpst_provider_instagram::Clock + Send + Sync,
{
    async fn delete_post(&self, post_id: &str) -> CanonicalDeleteOutcome {
        from_instagram(self.delete_known_id(post_id).await)
    }
}

#[async_trait::async_trait]
impl<T, K, R> LiveDeleter for crate::youtube::YouTubePublisher<T, K, R>
where
    T: xpst_provider_youtube::Transport + Send + Sync,
    K: xpst_provider_youtube::TokenSource + Send + Sync,
    R: Send + Sync,
{
    async fn delete_post(&self, post_id: &str) -> CanonicalDeleteOutcome {
        from_youtube(self.delete_known_id(post_id).await)
    }
}

/// Delete one destination through its adapter and settle the local record
/// through [`settle_local`]: the whole C10/C10b orchestration in one call,
/// platform outcome and local outcome reported separately.
pub async fn delete_and_settle(
    deleter: &dyn LiveDeleter,
    manager: &mut StateManager,
    video_id: &str,
    platform: &str,
    post_id: &str,
) -> Result<(CanonicalDeleteOutcome, LocalDeleteOutcome), xpst_state::StateError> {
    let outcome = deleter.delete_post(post_id).await;
    let local = settle_local(manager, video_id, platform, &outcome)?;
    Ok((outcome, local))
}
