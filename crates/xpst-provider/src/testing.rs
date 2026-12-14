//! A scripted [`DestinationPublisher`], so a caller can be tested without a
//! platform.
//!
//! Behind `cfg(test)` or the `test-support` feature: a shipping binary must not
//! link a fake that could be wired in by mistake.
//!
//! The fake is deliberately **not** a stub that answers `Published` to
//! everything. It records what it was asked, answers from a script, and refuses
//! a publish whose preflight would refuse — because a fake that certifies
//! anything is how a handler that never validates anything passes its tests.

use std::sync::Mutex;

use async_trait::async_trait;

use crate::contract::{
    AccessClass, ContentKind, DeleteOutcome, DeleteReport, DestinationPublisher,
    MediaTransportRule, ModalityCapability, PlatformId, ProviderCapabilities, ProviderOutcome,
    PublishIntent, ReconcileOutcome, Refusal, RefusalCode, Visibility,
};
use crate::unconfirmed::Unconfirmed;

/// One recorded call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// `preflight` was called.
    Preflight { delivery_key: String },
    /// `publish` was called.
    Publish { delivery_key: String },
    /// `reconcile` was called.
    Reconcile {
        delivery_key: String,
        known_post_id: Option<String>,
    },
    /// `delete` was called.
    Delete { post_id: String },
}

/// A `DestinationPublisher` that answers from a script and records every call.
pub struct FakePublisher {
    platform: PlatformId,
    capabilities: ProviderCapabilities,
    /// The refusal `preflight` returns, if any.
    preflight_refusal: Option<Refusal>,
    /// The outcomes `publish` returns, in order. The last one repeats.
    publish_script: Mutex<Vec<ProviderOutcome>>,
    /// The outcome `reconcile` returns.
    reconcile_outcome: ReconcileOutcome,
    /// The report `delete` returns.
    delete_report: Option<DeleteReport>,
    /// Every call, in order.
    calls: Mutex<Vec<Recorded>>,
}

impl FakePublisher {
    /// A publisher for `platform` that publishes successfully with `post_id`.
    #[must_use]
    pub fn publishing(platform: PlatformId, post_id: impl Into<String>) -> Self {
        let post_id = post_id.into();
        Self {
            platform,
            capabilities: default_capabilities(platform),
            preflight_refusal: None,
            publish_script: Mutex::new(vec![ProviderOutcome::Published { post_id, url: None }]),
            reconcile_outcome: ReconcileOutcome::Absent,
            delete_report: None,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// A publisher whose `preflight` refuses with `refusal`.
    #[must_use]
    pub fn refusing(platform: PlatformId, refusal: Refusal) -> Self {
        let mut fake = Self::publishing(platform, "unused");
        fake.preflight_refusal = Some(refusal);
        fake
    }

    /// Replace the capability document.
    #[must_use]
    pub fn with_capabilities(mut self, capabilities: ProviderCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Replace the publish script. The last entry repeats once exhausted.
    #[must_use]
    pub fn with_publish_script(self, outcomes: Vec<ProviderOutcome>) -> Self {
        *self.publish_script.lock().expect("publish script lock") = outcomes;
        self
    }

    /// Set the reconcile outcome.
    #[must_use]
    pub fn with_reconcile(mut self, outcome: ReconcileOutcome) -> Self {
        self.reconcile_outcome = outcome;
        self
    }

    /// Set the delete report.
    #[must_use]
    pub fn with_delete(mut self, report: DeleteReport) -> Self {
        self.delete_report = Some(report);
        self
    }

    /// Every call this fake received, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<Recorded> {
        self.calls.lock().expect("call log lock").clone()
    }

    /// How many times `publish` was called.
    #[must_use]
    pub fn publish_count(&self) -> usize {
        self.calls()
            .iter()
            .filter(|call| matches!(call, Recorded::Publish { .. }))
            .count()
    }

    fn record(&self, call: Recorded) {
        self.calls.lock().expect("call log lock").push(call);
    }
}

/// A plausible capability document for `platform`, for a test that does not care
/// about the numbers.
#[must_use]
pub fn default_capabilities(platform: PlatformId) -> ProviderCapabilities {
    ProviderCapabilities {
        platform,
        display_name: platform.label().to_owned(),
        access_class: AccessClass::PublicApi,
        max_caption_chars: 2_200,
        modalities: vec![
            ModalityCapability {
                kind: ContentKind::Text,
                transport: MediaTransportRule::None,
                max_items: 0,
                max_bytes: None,
                max_duration_seconds: None,
            },
            ModalityCapability {
                kind: ContentKind::Video,
                transport: MediaTransportRule::LocalFileOnly,
                max_items: 1,
                max_bytes: Some(256 * 1024 * 1024 * 1024),
                max_duration_seconds: Some(43_200),
            },
        ],
        supported_visibilities: vec![Visibility::Public, Visibility::Unlisted],
        supports_readback: true,
        supports_delete: true,
        gate_note: String::new(),
    }
}

#[async_trait]
impl DestinationPublisher for FakePublisher {
    fn platform(&self) -> PlatformId {
        self.platform
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    fn preflight(&self, intent: &PublishIntent) -> Result<(), Refusal> {
        self.record(Recorded::Preflight {
            delivery_key: intent.delivery_key.clone(),
        });
        match &self.preflight_refusal {
            Some(refusal) => Err(refusal.clone()),
            None => Ok(()),
        }
    }

    async fn publish(&self, intent: &PublishIntent) -> ProviderOutcome {
        self.record(Recorded::Publish {
            delivery_key: intent.delivery_key.clone(),
        });
        let mut script = self.publish_script.lock().expect("publish script lock");
        if script.is_empty() {
            return ProviderOutcome::Failed {
                class: crate::contract::FailureClass::Permanent,
                code: "FAKE_PUBLISHER_EMPTY_SCRIPT".to_owned(),
                detail: "the fake publisher had no outcome scripted".to_owned(),
            };
        }
        if script.len() > 1 {
            script.remove(0)
        } else {
            script[0].clone()
        }
    }

    async fn reconcile(
        &self,
        delivery_key: &str,
        _unconfirmed: Option<&Unconfirmed>,
        known_post_id: Option<&str>,
    ) -> ReconcileOutcome {
        self.record(Recorded::Reconcile {
            delivery_key: delivery_key.to_owned(),
            known_post_id: known_post_id.map(str::to_owned),
        });
        self.reconcile_outcome.clone()
    }

    async fn delete(&self, post_id: &str) -> DeleteReport {
        self.record(Recorded::Delete {
            post_id: post_id.to_owned(),
        });
        self.delete_report
            .clone()
            .unwrap_or_else(|| DeleteReport::deleted(post_id))
    }
}

/// A refusal a test can hand to [`FakePublisher::refusing`].
#[must_use]
pub fn refusal(code: RefusalCode, message: impl Into<String>) -> Refusal {
    Refusal::new(code, message)
}

/// A delete report a test can hand to [`FakePublisher::with_delete`].
#[must_use]
pub fn unsupported_delete(post_id: impl Into<String>) -> DeleteReport {
    DeleteReport {
        outcome: DeleteOutcome::Unsupported,
        post_id: post_id.into(),
        detail: Some("the fake publisher has no delete API".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{ContentKind, MediaProbe, PublishIntent, Visibility};

    fn intent() -> PublishIntent {
        PublishIntent {
            delivery_key: "youtube:abc".to_owned(),
            content_hash: "abc".to_owned(),
            content_kind: ContentKind::Text,
            caption: "hello".to_owned(),
            title: None,
            visibility: Visibility::Public,
            video_mode: None,
            media: Vec::new(),
            account_id: "default".to_owned(),
        }
    }

    #[tokio::test]
    async fn the_fake_publishes_records_and_reports_its_capabilities() {
        let fake = FakePublisher::publishing(PlatformId::Youtube, "vid-1");
        assert_eq!(fake.platform(), PlatformId::Youtube);
        assert!(fake.capabilities().supports(ContentKind::Video));

        assert!(fake.preflight(&intent()).is_ok());
        let outcome = fake.publish(&intent()).await;
        assert_eq!(
            outcome,
            ProviderOutcome::Published {
                post_id: "vid-1".to_owned(),
                url: None
            }
        );
        assert_eq!(fake.publish_count(), 1);
        assert_eq!(
            fake.calls(),
            vec![
                Recorded::Preflight {
                    delivery_key: "youtube:abc".to_owned()
                },
                Recorded::Publish {
                    delivery_key: "youtube:abc".to_owned()
                },
            ]
        );
    }

    #[tokio::test]
    async fn the_fake_refuses_when_it_was_told_to() {
        let fake = FakePublisher::refusing(
            PlatformId::Instagram,
            refusal(RefusalCode::PublicUrlRequired, "host the image"),
        );
        let refused = fake.preflight(&intent()).expect_err("a refusal");
        assert_eq!(refused.code, RefusalCode::PublicUrlRequired);
        assert_eq!(
            fake.publish_count(),
            0,
            "a refused preflight never publishes"
        );
    }

    #[tokio::test]
    async fn the_fake_reconciles_and_deletes_from_its_script() {
        let fake = FakePublisher::publishing(PlatformId::X, "1")
            .with_reconcile(ReconcileOutcome::Found {
                post_id: "1".to_owned(),
                url: Some("https://x.com/i/status/1".to_owned()),
            })
            .with_delete(unsupported_delete("1"));

        let found = fake.reconcile("x:abc", None, Some("1")).await;
        assert!(found.is_found());

        let report = fake.delete("1").await;
        assert_eq!(report.outcome, DeleteOutcome::Unsupported);
        assert_eq!(
            fake.calls(),
            vec![
                Recorded::Reconcile {
                    delivery_key: "x:abc".to_owned(),
                    known_post_id: Some("1".to_owned()),
                },
                Recorded::Delete {
                    post_id: "1".to_owned()
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_publish_script_repeats_its_last_entry() {
        let fake =
            FakePublisher::publishing(PlatformId::Bluesky, "first").with_publish_script(vec![
                ProviderOutcome::Published {
                    post_id: "first".to_owned(),
                    url: None,
                },
                ProviderOutcome::RateLimited {
                    retry_after_ms: Some(1_000),
                    detail: "slow down".to_owned(),
                },
            ]);
        assert!(fake.publish(&intent()).await.is_published());
        assert!(matches!(
            fake.publish(&intent()).await,
            ProviderOutcome::RateLimited { .. }
        ));
        // The last entry repeats rather than exhausting into a panic.
        assert!(matches!(
            fake.publish(&intent()).await,
            ProviderOutcome::RateLimited { .. }
        ));
        assert_eq!(fake.publish_count(), 3);
    }

    #[test]
    fn the_default_capabilities_are_plausible() {
        let caps = default_capabilities(PlatformId::Linkedin);
        assert_eq!(caps.platform, PlatformId::Linkedin);
        assert_eq!(caps.display_name, "LinkedIn");
        assert!(caps.supports(ContentKind::Text));
        assert!(caps.supports(ContentKind::Video));
        assert!(caps.supports_delete);
        // A probe default is all-`None`, which is "unmeasured", not "zero".
        assert_eq!(MediaProbe::default().bytes, None);
    }
}
