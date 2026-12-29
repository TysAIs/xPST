//! The publish loop: gate, provider, honest outcome, state write — in that order.
//!
//! The order is the safety property, not an implementation detail:
//!
//! 1. **Limits decision.** [`LimitsGate::check`] answers ALLOW / DEFER / REFUSE
//!    for one destination. DEFER records a deferral; REFUSE records the refusal
//!    code. Neither reaches a provider — a provider call made against a REFUSE is
//!    how an account gets limited.
//! 2. **Provider call.** Only on ALLOW, and only under an attempt lease held by
//!    this run (see [`ConfirmedPlan::claim`]).
//! 3. **Honest outcome.** The provider's answer is mapped to exactly one
//!    [`DestinationOutcome`]. A dedupe no-op is `SkippedDuplicate`; an ambiguous
//!    answer is `Unconfirmed` and keeps the lease.
//! 4. **State write.** The settled destination is handed to the
//!    [`StateSink`] afterwards, so nothing is recorded as a fact the provider did
//!    not report.
//!
//! Retries are owned here, once, with a bounded budget: a retryable failure is
//! retried inside the same limits allowance (it is still one publish), and the
//! loop stops at [`RetryBudget::max_attempts`]. An `Unconfirmed` outcome is never
//! retried inside the loop: it is reconciled first, on a later pass, and only an
//! explicit [`ReconcileOutcome::Absent`] allows the provider to be called again.
//!
//! Re-running a plan is safe by construction. [`Pipeline::publish`] works only on
//! destinations that are still actionable, so a plan whose first run published
//! two of three destinations publishes only the third when it is run again.
//! "By construction" only holds across a restart when the record is durable, so
//! the confirmed plan is written to [`crate::journal::PlanJournal`] at confirm
//! time and every settle and claim goes through [`StateSink`] — the shipped
//! implementation is [`crate::journal::JournalSink`], over the same atomic,
//! lock-guarded document primitive the state file uses.

use std::collections::BTreeMap;
use std::fmt;

use xpst_core::ingest::DestinationCapability;
use xpst_core::plan::{plan as plan_routes, RoutePlan, RouteRequest};

use crate::gate::{GateDecision, GateRequest, LimitsGate};
use crate::intent::{
    confirm, readback_published, ClaimError, ConfirmError, ConfirmedPlan, DestinationRecord,
    PublicationContent,
};
use crate::outcome::{
    DeferSource, DeferredOutcome, DestinationOutcome, DuplicateOutcome, FailedOutcome,
    FailureClass, OutcomeCounts, PlanState, PublishEvidence, PublishedOutcome, RefusalSource,
    RefusedOutcome, UnconfirmedOutcome,
};
use crate::provider::{ProviderOutcome, PublisherSet, ReconcileOutcome};

/// How long to wait when a platform rate-limits without saying for how long.
pub const DEFAULT_RATE_LIMIT_WAIT_MS: i64 = 15 * 60 * 1000;

/// How many provider calls one destination may cost in one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryBudget {
    max_attempts_per_destination: u32,
}

impl RetryBudget {
    /// The default: three calls, enough for a transient blip and no more.
    pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

    #[must_use]
    pub fn new(max_attempts_per_destination: u32) -> Self {
        Self {
            max_attempts_per_destination: max_attempts_per_destination.max(1),
        }
    }

    #[must_use]
    pub const fn max_attempts(self) -> u32 {
        self.max_attempts_per_destination
    }
}

impl Default for RetryBudget {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_ATTEMPTS)
    }
}

/// Somewhere a settled destination is persisted.
///
/// The pipeline calls [`StateSink::record`] exactly once per destination it
/// settles, after the outcome is recorded, and [`StateSink::claim`] before each
/// provider call. A write that fails is reported on the destination entry and
/// does not change the outcome — the provider already did what it did.
///
/// Both methods receive the destination's **standing record** (intent, outcome,
/// attempt count and lease), not just the report entry: a durable sink has to
/// write the whole record or it cannot answer "what has already happened here"
/// after a restart. [`crate::journal::JournalSink`] is the implementation this
/// engine ships.
pub trait StateSink {
    /// Persist one destination's standing record after it settles.
    fn record(
        &mut self,
        plan_id: &str,
        now_ms: i64,
        record: &DestinationRecord,
    ) -> Result<(), StateWriteError>;

    /// Persist the attempt lease **before** the provider is called.
    ///
    /// The default does nothing, which is honest for an in-memory sink: it has
    /// no crash to survive. A durable sink must implement it, because a claim
    /// that only lives in memory is a claim another process cannot see.
    fn claim(
        &mut self,
        _plan_id: &str,
        _now_ms: i64,
        _record: &DestinationRecord,
    ) -> Result<(), StateWriteError> {
        Ok(())
    }
}

/// A failed state write, with the reason a human needs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct StateWriteError {
    pub message: String,
}

impl StateWriteError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Everything one publish pass needs that is not the plan itself.
pub struct PublishContext<'a> {
    /// The caller's clock, milliseconds since the Unix epoch.
    pub now_ms: i64,
    /// The account publishes are charged to.
    pub account: &'a str,
    /// Who owns the attempts this pass makes. One owner per destination per
    /// attempt: a lease held by a different owner is refused, not stolen.
    pub owner: &'a str,
    /// Where settled destinations are persisted.
    pub state: Option<&'a mut dyn StateSink>,
    /// The account a publish is charged to, **per destination**, when the
    /// caller knows one.
    ///
    /// The limits ledger is keyed by `(platform, account)`, and the shipped
    /// engine charges a publish to the account's own handle
    /// (`accounts.<p>.username`, else `"default"`). A single `account` string
    /// would charge every destination of a multi-destination run to one
    /// account — which is how a per-account daily cap silently becomes a
    /// per-run one. `None` keeps the single-account behaviour for a caller that
    /// publishes to one destination.
    pub account_for: Option<&'a dyn Fn(&str) -> String>,
    /// The destinations whose adapter could not be built, and the sentence the
    /// shipped uploader raises for each.
    ///
    /// A missing credential is **that destination's** failure: the shipped
    /// engine builds one uploader per platform, the uploader raises
    /// (`YOUTUBE_UPLOAD_ERROR: …`, `X_API_V2_NOT_CONFIGURED: …`), and the run
    /// reports one failed row per affected destination while every other
    /// destination still publishes. A single message stamped onto every row
    /// would fail an X post with a YouTube sentence and never run it.
    ///
    /// A destination listed here is settled `Failed` (permanent, the uploader's
    /// own metadata) without a provider call, and is not journalled as an
    /// attempt: nothing was attempted.
    pub build_failures: &'a BTreeMap<String, String>,
}

impl<'a> PublishContext<'a> {
    /// The account `platform` is charged to, owned.
    ///
    /// Owned because the per-destination closure mints its answer; the caller
    /// holds it for the duration of one destination's pass.
    #[must_use]
    pub fn account_owned(&self, platform: &str) -> String {
        match self.account_for {
            Some(account_for) => account_for(platform),
            None => self.account.to_owned(),
        }
    }
}

/// What happened at one destination in this pass, and what stands for it now.
#[derive(Debug, Clone)]
pub struct DestinationReport {
    pub platform: String,
    /// The standing outcome for this destination, `None` if it has never been
    /// attempted and this pass did not attempt it either.
    pub outcome: Option<DestinationOutcome>,
    /// Whether this pass called the provider at least once.
    pub attempted_this_run: bool,
    /// Provider calls this pass spent.
    pub attempts_this_run: u32,
    /// Set when the state write after this destination failed.
    pub state_write_error: Option<String>,
}

impl DestinationReport {
    fn new(platform: impl Into<String>) -> Self {
        Self {
            platform: platform.into(),
            outcome: None,
            attempted_this_run: false,
            attempts_this_run: 0,
            state_write_error: None,
        }
    }

    /// A report entry for a destination whose outcome is already known.
    ///
    /// Used by the live path for the one outcome the pipeline cannot produce: an
    /// adapter that could not be built at all (a missing credential), which is a
    /// per-destination failure rather than a preflight refusal.
    #[must_use]
    pub fn from_outcome(platform: impl Into<String>, outcome: DestinationOutcome) -> Self {
        Self {
            platform: platform.into(),
            outcome: Some(outcome),
            // The run did try: it could not build the adapter, which is a
            // per-destination failure and must decide the exit code.
            attempted_this_run: true,
            attempts_this_run: 0,
            state_write_error: None,
        }
    }

    /// The outcome word, or `"pending"` when nothing has happened yet.
    #[must_use]
    pub fn outcome_word(&self) -> &'static str {
        self.outcome
            .as_ref()
            .map_or("pending", DestinationOutcome::as_str)
    }
}

/// The result of one publish pass over one plan.
#[derive(Debug, Clone)]
pub struct PlanReport {
    plan_id: String,
    entries: Vec<DestinationReport>,
}

impl PlanReport {
    /// A report built from entries a caller already has.
    ///
    /// Used by the live path for the one outcome the pipeline cannot produce: an
    /// adapter that could not be built at all (a missing credential), which is a
    /// per-destination failure rather than a preflight refusal.
    #[must_use]
    pub fn from_entries(plan_id: impl Into<String>, entries: Vec<DestinationReport>) -> Self {
        Self {
            plan_id: plan_id.into(),
            entries,
        }
    }

    /// Append one destination's row (a caller assembling a report by hand).
    pub fn push_entry(&mut self, entry: DestinationReport) {
        self.entries.push(entry);
    }

    /// Replace one destination's row in place (a caller that has the plan's own
    /// canonical row for a destination the pipeline already reported).
    ///
    /// `merge_plan_destinations` needs it: the pipeline refuses a disabled
    /// destination itself, so the row is already there — but with the planner's
    /// `PLATFORM_DISABLED: …` sentence where the shipped engine serves
    /// `skipped_unconnected_result`'s `SKIPPED_UNCONNECTED: …`.
    pub fn replace_entry(&mut self, index: usize, entry: DestinationReport) {
        if let Some(slot) = self.entries.get_mut(index) {
            *slot = entry;
        }
    }

    /// A report for a run whose adapters could not be built.
    ///
    /// The shipped engine builds one uploader per platform, the uploader raises
    /// (`BLUESKY_NOT_CONFIGURED`, `YOUTUBE_UPLOAD_ERROR: …`,
    /// `X_API_V2_NOT_CONFIGURED: …`), and the upload service turns that into a
    /// failed `UploadResult` — so the run reports one failed row per destination
    /// the plan would have published to, and exits the auth family. The
    /// `attempted_this_run` flag is what makes the exit code decide on it.
    ///
    /// Each entry carries **its own** platform's sentence and code: a single
    /// message stamped onto every row would fail an X post with a YouTube
    /// sentence.
    #[must_use]
    pub fn credential_failure(
        plan_id: impl Into<String>,
        platforms: impl IntoIterator<Item = (String, String)>,
        caption: &str,
        has_media: bool,
    ) -> Self {
        Self::credential_failure_for_route(plan_id, platforms, caption, has_media, "video")
    }

    /// The same, for a caller that knows the route the attempt took.
    ///
    /// The shipped `upload_service` stamps `caption_sent` on the MEDIA path
    /// only, so a TEXT post to X that fails on a missing credential carries
    /// `{}` — the text path never writes it.
    #[must_use]
    pub fn credential_failure_for_route(
        plan_id: impl Into<String>,
        platforms: impl IntoIterator<Item = (String, String)>,
        caption: &str,
        has_media: bool,
        route: &str,
    ) -> Self {
        let entries = platforms
            .into_iter()
            .map(|(platform, message)| {
                let code = credential_failure_code(&platform).to_owned();
                let metadata =
                    credential_failure_metadata_for(&platform, caption, has_media, route);
                let declared_retryable = credential_failure_declares_retryable(&platform);
                DestinationReport::from_outcome(
                    platform,
                    DestinationOutcome::Failed(FailedOutcome {
                        class: FailureClass::Permanent,
                        code,
                        detail: message,
                        attempts: 0,
                        metadata,
                        declared_retryable,
                    }),
                )
            })
            .collect();
        Self::from_entries(plan_id, entries)
    }

    #[must_use]
    pub fn plan_id(&self) -> &str {
        &self.plan_id
    }

    #[must_use]
    pub fn entries(&self) -> &[DestinationReport] {
        &self.entries
    }

    #[must_use]
    pub fn entry(&self, platform: &str) -> Option<&DestinationReport> {
        let key = crate::intent::normalize_platform(platform);
        self.entries.iter().find(|entry| entry.platform == key)
    }

    /// One bucket per outcome, over the whole plan.
    ///
    /// The buckets sum to the number of destinations. Nothing is folded: a
    /// dedupe no-op is counted as `skipped_duplicate` and never as `published`.
    #[must_use]
    pub fn counts(&self) -> OutcomeCounts {
        let mut counts = OutcomeCounts::default();
        for entry in &self.entries {
            counts.add(entry.outcome.as_ref());
        }
        counts
    }

    #[must_use]
    pub fn state(&self) -> PlanState {
        PlanState::from_counts(&self.counts())
    }

    /// Destinations whose post is live now, because this plan put it there.
    #[must_use]
    pub fn published(&self) -> Vec<&str> {
        self.with_word("published")
    }

    /// Destinations whose content was already live.
    #[must_use]
    pub fn skipped_duplicates(&self) -> Vec<&str> {
        self.with_word("skipped_duplicate")
    }

    /// Destinations still waiting out a window.
    #[must_use]
    pub fn deferred(&self) -> Vec<&str> {
        self.with_word("deferred")
    }

    /// Destinations that may have posted and must be reconciled.
    #[must_use]
    pub fn unconfirmed(&self) -> Vec<&str> {
        self.with_word("unconfirmed")
    }

    fn with_word(&self, word: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|entry| entry.outcome_word() == word)
            .map(|entry| entry.platform.as_str())
            .collect()
    }
}

/// Why a pass could not run at all.
///
/// These are refused *before* the first gate or provider call, so a plan is
/// never half-executed because of a wiring or ownership mistake.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PublishError {
    #[error(
        "cannot publish to {platform}: its attempt is leased to {owner} (attempt {attempt_no})"
    )]
    DestinationLeased {
        platform: String,
        owner: String,
        attempt_no: u32,
    },
    #[error("no publisher is registered for {platform}, which this plan would publish to")]
    NoPublisher { platform: String },
    #[error(transparent)]
    Claim(#[from] ClaimError),
}

/// The plan → confirm → publish pipeline.
///
/// It owns no state of its own: the plan carries per-destination progress, the
/// gate owns pacing, and the publishers own the platform protocols.
pub struct Pipeline<'a> {
    gate: &'a mut dyn LimitsGate,
    publishers: PublisherSet<'a>,
    budget: RetryBudget,
}

impl<'a> Pipeline<'a> {
    #[must_use]
    pub fn new(gate: &'a mut dyn LimitsGate, publishers: PublisherSet<'a>) -> Self {
        Self {
            gate,
            publishers,
            budget: RetryBudget::default(),
        }
    }

    #[must_use]
    pub fn with_budget(mut self, budget: RetryBudget) -> Self {
        self.budget = budget;
        self
    }

    #[must_use]
    pub fn budget(&self) -> RetryBudget {
        self.budget
    }

    /// Step one: decide, per destination, whether this content may be published.
    #[must_use]
    pub fn plan(
        &self,
        request: &RouteRequest,
        destinations: &[DestinationCapability],
    ) -> RoutePlan {
        plan_routes(request, destinations)
    }

    /// Step two: freeze the plan into per-destination intents.
    pub fn confirm(
        &self,
        plan: &RoutePlan,
        content: &PublicationContent,
    ) -> Result<ConfirmedPlan, ConfirmError> {
        confirm(plan, content)
    }

    /// Step three: publish what the plan still has outstanding.
    pub async fn publish(
        &mut self,
        plan: &mut ConfirmedPlan,
        context: PublishContext<'_>,
    ) -> Result<PlanReport, PublishError> {
        let PublishContext {
            now_ms,
            account,
            owner,
            mut state,
            account_for,
            build_failures,
        } = context;

        // Preflight both blockers before anything is called: a live foreign
        // lease means another owner is mid-attempt on this destination, and a
        // missing publisher means this plan cannot be executed at all. Refusing
        // up front is what keeps a pass from publishing half a plan and
        // reporting the rest as something it never tried.
        //
        // Only a *live* lease blocks: one whose owner was killed must lapse, or
        // the destination could never be published again.
        for record in plan.destinations() {
            if !record.needs_work(now_ms) {
                continue;
            }
            if let Some(lease) = record.active_lease(now_ms) {
                if lease.owner != owner {
                    return Err(PublishError::DestinationLeased {
                        platform: record.platform().to_owned(),
                        owner: lease.owner.clone(),
                        attempt_no: lease.attempt_no,
                    });
                }
            }
            // A destination whose adapter could not be built is settled as its
            // own failure below, so it needs no publisher.
            if record.intent().is_some()
                && !build_failures.contains_key(record.platform())
                && self.publishers.get(record.platform()).is_none()
            {
                return Err(PublishError::NoPublisher {
                    platform: record.platform().to_owned(),
                });
            }
        }

        let mut entries = Vec::with_capacity(plan.destinations().len());
        for index in 0..plan.destinations().len() {
            let platform = plan.destinations()[index].platform().to_owned();
            let mut report = DestinationReport::new(platform.clone());

            if !plan.destinations()[index].needs_work(now_ms) {
                report.outcome = plan.destinations()[index].outcome().cloned();
                entries.push(report);
                continue;
            }

            // ── The uploader's own build failure, per destination. ──
            //
            // The shipped engine builds one uploader per platform; a missing
            // credential makes THAT uploader raise, and the run reports one
            // failed row for it while every other destination still publishes.
            // Settling it here (before the gate, before any provider call) is
            // what keeps one destination's credential from failing the others.
            if let Some(message) = build_failures.get(&platform) {
                let (caption, has_media) = plan.destinations()[index]
                    .intent()
                    .map_or(("", false), |intent| {
                        (intent.caption.as_str(), !intent.media.is_empty())
                    });
                plan.settle(
                    index,
                    DestinationOutcome::Failed(FailedOutcome {
                        class: FailureClass::Permanent,
                        code: credential_failure_code(&platform).to_owned(),
                        detail: message.clone(),
                        attempts: plan.attempts(index),
                        // The shipped uploader's own metadata for a missing
                        // credential, which the MCP document serves verbatim.
                        metadata: credential_failure_metadata(&platform, caption, has_media),
                        // Whether the shipped uploader DECLARED a retryability
                        // class for a missing credential is per provider:
                        // Bluesky's `_failure(..., code="auth")` sets
                        // `retryable=False` (so the row carries both keys), while
                        // YouTube's `YOUTUBE_UPLOAD_ERROR` and X's
                        // `X_API_V2_NOT_CONFIGURED` leave it unset (so the row
                        // carries neither).
                        declared_retryable: credential_failure_declares_retryable(&platform),
                    }),
                );
                plan.release(&platform, owner);
                report.outcome = plan.destinations()[index].outcome().cloned();
                report.attempted_this_run = true;
                write_state(&mut state, plan, index, now_ms, &mut report);
                entries.push(report);
                continue;
            }

            // The account this destination is charged to: the caller's
            // per-destination answer when it has one, else the single account.
            let charged = match account_for {
                Some(account_for) => account_for(&platform),
                None => account.to_owned(),
            };
            self.run_destination(
                plan,
                index,
                Run {
                    now_ms,
                    account: &charged,
                    owner,
                },
                &mut report,
                &mut state,
            )
            .await?;
            report.outcome = plan.destinations()[index].outcome().cloned();
            write_state(&mut state, plan, index, now_ms, &mut report);
            entries.push(report);
        }

        Ok(PlanReport {
            plan_id: plan.plan_id().to_owned(),
            entries,
        })
    }

    /// One destination, in the order that keeps the account safe.
    async fn run_destination(
        &mut self,
        plan: &mut ConfirmedPlan,
        index: usize,
        run: Run<'_>,
        report: &mut DestinationReport,
        state: &mut Option<&mut dyn StateSink>,
    ) -> Result<(), PublishError> {
        let platform = plan.destinations()[index].platform().to_owned();
        let Some(intent) = plan.destinations()[index].intent().cloned() else {
            // The plan refused this destination: nothing to hand a provider.
            return Ok(());
        };
        let publisher =
            self.publishers
                .get(&platform)
                .ok_or_else(|| PublishError::NoPublisher {
                    platform: platform.clone(),
                })?;

        // ── An unconfirmed attempt is reconciled before anything else. ──
        if matches!(
            plan.destinations()[index].outcome(),
            Some(DestinationOutcome::Unconfirmed(_))
        ) {
            let attempt_no = plan.claim(&platform, run.owner, run.now_ms)?;
            write_claim(state, plan, index, run.now_ms, report);
            match publisher.reconcile(&intent.key).await {
                ReconcileOutcome::Found { post_id, url } => {
                    plan.settle(
                        index,
                        DestinationOutcome::Published(readback_published(post_id, url)),
                    );
                    plan.release(&platform, run.owner);
                    return Ok(());
                }
                ReconcileOutcome::Unknown { detail, .. } => {
                    // The lease stays with this owner: nobody else may resolve
                    // the same ambiguous attempt.
                    plan.settle(
                        index,
                        DestinationOutcome::Unconfirmed(UnconfirmedOutcome {
                            code: "RECONCILE_UNKNOWN".to_owned(),
                            detail,
                            attempt: attempt_no,
                            // The read-back answered, not the uploader: there is
                            // no uploader metadata to carry.
                            metadata: serde_json::Map::new(),
                        }),
                    );
                    return Ok(());
                }
                ReconcileOutcome::Absent => {
                    // Proven not published, so a retry cannot double-post.
                    plan.release(&platform, run.owner);
                }
            }
        }

        // ── The limits decision, always before a provider call. ──
        let decision = self.gate.check(&GateRequest {
            platform: &platform,
            account: run.account,
            now_ms: run.now_ms,
            asset: Some(plan.content_hash()),
        });
        match decision {
            GateDecision::Refuse {
                code,
                detail,
                retry_after_ms,
            } => {
                // A limits refusal is the shipped `upload_to_platform` cooldown
                // branch: the document reports `deferred` with the ledger's own
                // `until_iso`, and the MCP document serves the branch's own
                // metadata verbatim. Any other refusal carries none.
                let mut metadata = serde_json::Map::new();
                if let Some(wait_ms) = retry_after_ms {
                    // `retry_after_ms` is a DURATION (the gate answers
                    // `until - now`), so the instant is `now + wait`.
                    let until_ms = run.now_ms.saturating_add(wait_ms);
                    metadata.insert("deferred".to_owned(), serde_json::json!(true));
                    metadata.insert("cooldown".to_owned(), serde_json::json!(true));
                    metadata.insert("dry_run".to_owned(), serde_json::json!(false));
                    let until_iso = self
                        .gate
                        .cooldown_record(&platform)
                        .and_then(|record| {
                            record
                                .get("until_iso")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| xpst_limits::iso_from_ms(until_ms));
                    metadata.insert("resume_after".to_owned(), serde_json::json!(until_iso));
                    let remaining_s = (wait_ms as f64) / 1000.0;
                    metadata.insert(
                        "remaining_s".to_owned(),
                        serde_json::json!(round_half_even(remaining_s)),
                    );
                }
                plan.settle(
                    index,
                    DestinationOutcome::Refused(RefusedOutcome {
                        code,
                        detail,
                        source: RefusalSource::Limits,
                        retry_after_ms,
                        plan_state: None,
                        metadata,
                    }),
                );
                plan.release(&platform, run.owner);
                return Ok(());
            }
            GateDecision::Defer { until_ms, detail } => {
                // The shipped `upload_to_platform` cooldown branch builds the
                // uploader's own `UploadResult` metadata, and the MCP document
                // serves it verbatim: `{deferred: true, cooldown: true,
                // dry_run: false, resume_after: <until_iso>, remaining_s:
                // <seconds>}`. `resume_after` is the cooldown ledger's own
                // `until_iso` — a naive local instant — and `remaining_s` is
                // `round(remaining, 1)`.
                let mut metadata = serde_json::Map::new();
                metadata.insert("deferred".to_owned(), serde_json::json!(true));
                metadata.insert("cooldown".to_owned(), serde_json::json!(true));
                metadata.insert("dry_run".to_owned(), serde_json::json!(false));
                let until_iso = self
                    .gate
                    .cooldown_record(&platform)
                    .and_then(|record| {
                        record
                            .get("until_iso")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| xpst_limits::iso_from_ms(until_ms));
                metadata.insert("resume_after".to_owned(), serde_json::json!(until_iso));
                let remaining_s = (until_ms.saturating_sub(run.now_ms) as f64) / 1000.0;
                metadata.insert(
                    "remaining_s".to_owned(),
                    serde_json::json!(round_half_even(remaining_s)),
                );
                plan.settle(
                    index,
                    DestinationOutcome::Deferred(DeferredOutcome {
                        resume_after_ms: until_ms,
                        source: DeferSource::Pacing,
                        detail,
                        // The gate answered, not a provider: the metadata is the
                        // shipped cooldown branch's own shape, not an uploader's.
                        metadata,
                    }),
                );
                plan.release(&platform, run.owner);
                return Ok(());
            }
            GateDecision::Allow => {}
        }

        // ── Provider attempts, bounded, one lease at a time. ──
        loop {
            let attempt_no = plan.claim(&platform, run.owner, run.now_ms)?;
            plan.count_attempt(index);
            write_claim(state, plan, index, run.now_ms, report);
            report.attempted_this_run = true;
            report.attempts_this_run = report.attempts_this_run.saturating_add(1);

            let outcome = publisher.publish(&intent).await;
            let attempts = plan.attempts(index);
            match outcome {
                ProviderOutcome::Published {
                    post_id,
                    url,
                    cid,
                    handle,
                    metadata,
                } => {
                    plan.settle(
                        index,
                        DestinationOutcome::Published(PublishedOutcome {
                            post_id,
                            url,
                            evidence: PublishEvidence::Provider,
                            cid,
                            handle,
                            metadata,
                        }),
                    );
                    plan.release(&platform, run.owner);
                    return Ok(());
                }
                ProviderOutcome::Duplicate {
                    existing_post_id,
                    detail,
                } => {
                    plan.settle(
                        index,
                        DestinationOutcome::SkippedDuplicate(DuplicateOutcome {
                            existing_post_id,
                            detail,
                        }),
                    );
                    plan.release(&platform, run.owner);
                    return Ok(());
                }
                ProviderOutcome::Deferred {
                    resume_after_ms,
                    detail,
                } => {
                    plan.settle(
                        index,
                        DestinationOutcome::Deferred(DeferredOutcome {
                            resume_after_ms,
                            source: DeferSource::Provider,
                            detail,
                            metadata: serde_json::Map::new(),
                        }),
                    );
                    plan.release(&platform, run.owner);
                    return Ok(());
                }
                ProviderOutcome::Refused { code, detail } => {
                    plan.settle(
                        index,
                        DestinationOutcome::Refused(RefusedOutcome {
                            code,
                            detail,
                            source: RefusalSource::Provider,
                            retry_after_ms: None,
                            plan_state: None,
                            metadata: serde_json::Map::new(),
                        }),
                    );
                    plan.release(&platform, run.owner);
                    return Ok(());
                }
                ProviderOutcome::RateLimited {
                    retry_after_ms,
                    detail,
                    metadata,
                } => {
                    self.gate.note_rate_limit(
                        &platform,
                        run.account,
                        run.now_ms,
                        retry_after_ms,
                        &detail,
                    );
                    let wait = retry_after_ms.unwrap_or(DEFAULT_RATE_LIMIT_WAIT_MS);
                    plan.settle(
                        index,
                        DestinationOutcome::Deferred(DeferredOutcome {
                            resume_after_ms: run.now_ms.saturating_add(wait),
                            source: DeferSource::RateLimit,
                            detail,
                            metadata,
                        }),
                    );
                    plan.release(&platform, run.owner);
                    return Ok(());
                }
                ProviderOutcome::Unknown {
                    detail,
                    code,
                    metadata,
                } => {
                    // Possibly published. Keep the lease and make a retry go
                    // through reconcile first.
                    //
                    // The adapter's own code is carried through when it named
                    // one (`YOUTUBE_UPLOAD_UNCONFIRMED`), because the shipped
                    // document reports the uploader's code and a caller branches
                    // on it; the generic code is the fallback for an adapter
                    // that only has a sentence.
                    plan.settle(
                        index,
                        DestinationOutcome::Unconfirmed(UnconfirmedOutcome {
                            code: code.unwrap_or_else(|| "PROVIDER_OUTCOME_UNKNOWN".to_owned()),
                            detail,
                            attempt: attempt_no,
                            metadata,
                        }),
                    );
                    return Ok(());
                }
                ProviderOutcome::Failed {
                    class,
                    code,
                    detail,
                    metadata,
                    declared_retryable,
                } => {
                    let retry = report.attempts_this_run < self.budget.max_attempts()
                        && class == crate::outcome::FailureClass::Retryable;
                    if retry {
                        // Still one publish under one limits allowance; the
                        // lease is re-taken so the attempt is owned throughout.
                        continue;
                    }
                    plan.settle(
                        index,
                        DestinationOutcome::Failed(FailedOutcome {
                            class,
                            code,
                            detail,
                            attempts,
                            metadata,
                            declared_retryable,
                        }),
                    );
                    plan.release(&platform, run.owner);
                    return Ok(());
                }
            }
        }
    }
}

/// The per-pass facts every destination needs.
#[derive(Clone, Copy)]
struct Run<'a> {
    now_ms: i64,
    account: &'a str,
    owner: &'a str,
}

/// The stable code a destination's missing-credential failure carries.
///
/// The shipped uploader's own code, so a caller that branches on it (and the
/// exit-code family, which reads the detail text) sees the same fact Python
/// reports. A destination with no known code falls back to the generic one.
#[must_use]
pub fn credential_failure_code(platform: &str) -> &'static str {
    match crate::intent::normalize_platform(platform).as_str() {
        "bluesky" => "BLUESKY_NOT_CONFIGURED",
        "youtube" => "YOUTUBE_AUTH_EXPIRED",
        "x" => "X_API_V2_NOT_CONFIGURED",
        _ => "DESTINATION_NOT_CONFIGURED",
    }
}

/// Whether the shipped uploader declares a retryability class for a missing
/// credential.
///
/// `_result_to_dict` emits `retryable`/`terminal` only when
/// `UploadResult.retryable is not None`, and the shipped uploaders disagree:
/// Bluesky's `_failure(..., code="auth")` sets `retryable=False`, while
/// YouTube's `YOUTUBE_UPLOAD_ERROR` and X's `X_API_V2_NOT_CONFIGURED` leave it
/// unset. The document differs, so the fact is recorded per provider.
#[must_use]
pub fn credential_failure_declares_retryable(platform: &str) -> bool {
    crate::intent::normalize_platform(platform) == "bluesky"
}

/// The uploader's own metadata for a missing credential.
///
/// The shipped `UploadResult.metadata` for a missing credential depends on HOW
/// the uploader failed, and the MCP document serves it verbatim:
///
/// * **Bluesky** raises from `_create_session`, so the upload service's
///   `except` branch builds a fresh result and stamps `{"code": "auth"}`.
/// * **YouTube** returns a failed result from `upload`, so the media path's
///   `upload_result.metadata["caption_sent"] = caption` runs on it — the row
///   carries the copy it was handed, not an auth code.
/// * **X** returns a failed result from `_post_text_api_v2`; the text path does
///   not stamp `caption_sent`, so the row carries `{}`. Its media path does
///   stamp it, so a video post carries `{"caption_sent": …}`.
#[must_use]
pub fn credential_failure_metadata(
    platform: &str,
    caption: &str,
    has_media: bool,
) -> serde_json::Value {
    credential_failure_metadata_for(platform, caption, has_media, "video")
}

/// The same, for a caller that knows the route the attempt took.
///
/// The shipped `upload_service` stamps `caption_sent` on the MEDIA path only
/// (`upload_to_platform`), so a TEXT post to X that fails on a missing
/// credential carries `{}` — the text path never writes it. A batch command
/// that published a video and one that published text therefore report
/// different `metadata` objects for the same missing credential, and the
/// document is compared.
pub fn credential_failure_metadata_for(
    platform: &str,
    caption: &str,
    has_media: bool,
    route: &str,
) -> serde_json::Value {
    let media_route = route != "text";
    match crate::intent::normalize_platform(platform).as_str() {
        "bluesky" => serde_json::json!({"code": "auth"}),
        "youtube" => serde_json::json!({"caption_sent": caption}),
        "x" if has_media && media_route => serde_json::json!({"caption_sent": caption}),
        _ => serde_json::Value::Object(serde_json::Map::new()),
    }
}

fn write_state(
    state: &mut Option<&mut dyn StateSink>,
    plan: &ConfirmedPlan,
    index: usize,
    now_ms: i64,
    report: &mut DestinationReport,
) {
    let Some(sink) = state.as_mut() else {
        return;
    };
    let Some(record) = plan.destinations().get(index) else {
        return;
    };
    if let Err(error) = sink.record(plan.plan_id(), now_ms, record) {
        report.state_write_error = Some(error.to_string());
    }
}

/// Persist the attempt lease before the provider is called.
///
/// This is the write that makes the lease mean something across processes: if
/// this process dies mid-attempt, the record already says who was attempting
/// what, so the next run waits for the lease to lapse instead of publishing a
/// second copy.
fn write_claim(
    state: &mut Option<&mut dyn StateSink>,
    plan: &ConfirmedPlan,
    index: usize,
    now_ms: i64,
    report: &mut DestinationReport,
) {
    let Some(sink) = state.as_mut() else {
        return;
    };
    let Some(record) = plan.destinations().get(index) else {
        return;
    };
    if let Err(error) = sink.claim(plan.plan_id(), now_ms, record) {
        report.state_write_error = Some(error.to_string());
    }
}

impl fmt::Display for DestinationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.platform, self.outcome_word())
    }
}

/// `round(value, 1)` with CPython's tie rule.
///
/// Python rounds a decimal tie to the nearest EVEN digit (`round(2.5) == 2`),
/// and `upload_to_platform` renders the cooldown's `remaining_s` with
/// `round(remaining, 1)`. `f64::round` rounds half AWAY from zero, so a tie
/// would print `2.5` where the shipped document prints `2.4` — a one-character
/// document diff. The tie is detected on the exact binary value, which is what
/// CPython's `_Py_dg_dtoa`-based `round` does too.
fn round_half_even(value: f64) -> f64 {
    let scaled = value * 10.0;
    let floor = scaled.floor();
    let fraction = scaled - floor;
    let rounded = if (fraction - 0.5).abs() < f64::EPSILON * scaled.abs().max(1.0) {
        // A tie: pick the even neighbour.
        if floor % 2.0 == 0.0 {
            floor
        } else {
            floor + 1.0
        }
    } else {
        scaled.round()
    };
    rounded / 10.0
}
