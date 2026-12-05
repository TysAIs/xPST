//! The live publish: one request → the posting window → the pipeline → the
//! provider → `state.json`, in the order that keeps the account safe.
//!
//! This is the composition tranche 4 stopped short of. It owns no decision of
//! its own; it calls, in the shipped engine's order:
//!
//! 1. **The destination set** (`resolve_targets`, never an implied "all") and the
//!    one content verdict — the same values the dry run reports, so the two
//!    surfaces cannot disagree about what was asked for.
//! 2. **The posting window, as a side effect** ([`crate::defer`]): outside
//!    08:00–23:00 local the post is queued (or refused, on a paused deployment)
//!    and nothing is published. This happens *before* the engine is built, as
//!    Python does, so a deferred post never touches a provider.
//! 3. **The pipeline's plan → confirm → publish** ([`xpst_pipeline::Pipeline`]),
//!    with the **claiming** gate ([`crate::gate::DualLedgerGate`]) and the real
//!    [`crate::state_sink::StateDocumentSink`]. The pipeline owns the order
//!    (limits decision → provider call → honest outcome → state write) and the
//!    retry budget; this module only supplies the seams.
//! 4. **The report**, in the shape the surface serves.
//!
//! ## What is deliberately different from the dry run
//!
//! * The gate **claims**. A dry run asks the advisory path so it writes nothing;
//!   a live publish that used the advisory path would post without recording a
//!   slot, which is how an account gets limited.
//! * The plan is **journalled** (`plans/<plan-id>.json`) before the first
//!   provider call, so a crash mid-publish resumes instead of re-publishing.
//! * A destination the plan refused is **not** attempted, and a destination with
//!   no registered publisher is a preflight refusal (`NoPublisher`) rather than a
//!   half-executed plan.
//!
//! ## What is deliberately the same
//!
//! * `--visibility` still has no default (design risk #8). Bluesky has no
//!   per-post visibility mode at all, so it is an ADVISE destination: the post
//!   publishes and the plan says PUBLIC.
//! * An unconfirmed attempt is its own outcome (design risk #6): it keeps the
//!   lease, is reconciled before any retry, and is never counted as a post or as
//!   a failure.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use xpst_core::ingest::DestinationCapability;
use xpst_core::plan::{MediaMeasurement, RouteRequest};
use xpst_core::preflight::PreflightHost;
use xpst_pipeline::intent::{ConfirmedPlan, MediaRef, PublicationContent};
use xpst_pipeline::journal::{JournalSink, PlanJournal};
use xpst_pipeline::outcome::{DestinationOutcome, PlanState};
use xpst_pipeline::pipeline::{DestinationReport, PlanReport, PublishContext, PublishError};
use xpst_pipeline::provider::PublisherSet;
use xpst_pipeline::Pipeline;
use xpst_surface::preflight::Host;

use crate::bluesky::BlueskyPublisher;
use crate::compose::{compose, Composition, PlanShape};
use crate::defer::{defer_manual_post, DeferContext, WindowVerdict};
use crate::gate::DualLedgerGate;
use crate::request::PostRequest;
use crate::state_sink::StateDocumentSink;

/// The platform ids this engine can publish to today.
///
/// One entry, and it is the point of the tranche: Bluesky is the reference
/// provider. A destination outside this set is reported `unavailable` with the
/// reason, never silently dropped and never attempted.
pub const PUBLISHABLE: [&str; 1] = ["bluesky"];

/// Everything a live run needs from the caller.
pub struct LiveContext<'a> {
    pub host: &'a Host<'a>,
    pub config_dir: &'a Path,
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The caller's clock, milliseconds since the Unix epoch.
    pub now_ms: i64,
    /// The instant the posting window is evaluated at.
    pub now: jiff::ZonedDateTime,
    /// The account a publish is charged to, per platform.
    pub account: &'a dyn Fn(&str) -> String,
    /// Who owns the attempts this run makes (one owner per destination).
    pub owner: &'a str,
    /// The `PostPlanRequest` knobs this surface sets.
    pub shape: PlanShape,
}

/// What a live run did.
pub enum LiveOutcome {
    /// The posting window queued the post (or refused it on a paused deployment).
    Window(WindowVerdict),
    /// The request was refused before any uploader would run.
    Refused {
        /// The refusal sentences, in the order the shipped engine reports them.
        blockers: Vec<String>,
        /// The content verdict, for the payload.
        content: Value,
    },
    /// The plan resolved to no destination at all.
    NoDestinations { code: String, message: String },
    /// The plan says nothing will publish (every destination is unconnected or
    /// cannot take this format). Not a failure.
    NothingToPublish {
        composition: Box<Composition>,
        /// The per-destination states, in the shipped vocabulary.
        states: Vec<Value>,
        /// `skipped`, `refused` or `failed`.
        status: String,
    },
    /// The publish ran. `report` is the pipeline's own report.
    Published {
        composition: Box<Composition>,
        report: Box<PlanReport>,
        /// The per-destination states, in the shipped vocabulary.
        states: Vec<Value>,
        /// `posted`, `partial`, `deferred`, `refused` or `failed`.
        status: String,
        /// The `video_id` the state document was keyed on.
        video_id: String,
        /// The rate limits this run recorded, for the payload.
        rate_limits: Vec<crate::gate::RecordedHit>,
        /// The cooldown-ledger write failure, if any.
        cooldown_write_error: Option<String>,
    },
    /// The publish could not start (a wiring or ownership problem).
    Failed { code: String, message: String },
}

/// `compute_content_hash(file_path, filename)` — the shipped dedupe fingerprint.
///
/// `sha256(filename ‖ size ‖ first 64 KiB ‖ last 64 KiB)[:16]`, exactly as
/// `src/xpst/utils/content_hash.py` computes it. A file that cannot be read
/// contributes only its name, which is what Python's `except OSError: pass`
/// leaves behind.
#[must_use]
pub fn compute_content_hash(path: &Path) -> String {
    let mut hasher = Sha256::new();
    if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
        hasher.update(name.as_bytes());
    }
    if let Ok(metadata) = std::fs::metadata(path) {
        hasher.update(metadata.len().to_string().as_bytes());
        if let Ok(mut file) = std::fs::File::open(path) {
            use std::io::{Read, Seek, SeekFrom};
            let mut chunk = vec![0u8; 65_536];
            if let Ok(read) = file.read(&mut chunk) {
                hasher.update(&chunk[..read]);
            }
            if metadata.len() > 65_536 {
                let start = metadata.len().saturating_sub(65_536);
                if file.seek(SeekFrom::Start(start)).is_ok() {
                    if let Ok(read) = file.read(&mut chunk) {
                        hasher.update(&chunk[..read]);
                    }
                }
            }
        }
    }
    let digest = hasher.finalize();
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The `video_id` a run records under.
///
/// A text post keys on the text itself (`text-<sha256[:8]>`), a media post on
/// `<stem>-<content_hash[:8]>` — the shipped engine's two rules, so a Rust post
/// and a Python post of the same content land under one id.
#[must_use]
pub fn video_id_for(request: &PostRequest, route: &str) -> String {
    if route == crate::defer::TEXT_ROUTE {
        let identity = if request.body.is_empty() {
            let mut overrides: Vec<&str> = request
                .caption_for
                .values()
                .filter_map(|over| over.text.as_deref())
                .collect();
            overrides.sort_unstable();
            overrides.join("")
        } else {
            request.body.clone()
        };
        let digest = Sha256::digest(identity.as_bytes());
        let short: String = digest
            .iter()
            .take(4)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        return format!("text-{short}");
    }
    let Some(first) = request.media_paths.first() else {
        return format!("{route}-plan");
    };
    let path = Path::new(first);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let hash = compute_content_hash(path);
    format!("{stem}-{}", &hash[..hash.len().min(8)])
}

/// The content identity the pipeline's idempotency key is derived from.
///
/// For a media post this is the file fingerprint (so the same file is one
/// delivery); for a text post it is the text. It is stable across runs, which is
/// what makes a retry address the same record.
#[must_use]
pub fn content_identity(request: &PostRequest, route: &str) -> String {
    if route == crate::defer::TEXT_ROUTE {
        let mut hasher = Sha256::new();
        hasher.update(request.body.as_bytes());
        for (platform, over) in &request.caption_for {
            hasher.update(platform.as_bytes());
            hasher.update([0u8]);
            if let Some(text) = &over.text {
                hasher.update(text.as_bytes());
            }
            hasher.update([0u8]);
        }
        return format!("{:x}", hasher.finalize());
    }
    let mut hasher = Sha256::new();
    for path in &request.media_paths {
        hasher.update(compute_content_hash(Path::new(path)).as_bytes());
        hasher.update([0u8]);
    }
    hasher.update(request.body.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Run one live publish.
///
/// `publisher` is the Bluesky adapter the caller built (live or scripted). It is
/// registered into the pipeline's [`PublisherSet`] here, so there is exactly one
/// composition path.
pub async fn publish_live<T>(
    context: &LiveContext<'_>,
    request: &PostRequest,
    publisher: &BlueskyPublisher<T>,
) -> LiveOutcome
where
    T: xpst_provider_bluesky::BlueskyTransport + 'static,
{
    // ── 1. The destination set and the one content verdict ─────────────────
    let composition = compose(
        context.host,
        request,
        context.now_ms,
        context.account,
        &read_only_limits(context.config_dir, context.now_ms),
        context.shape,
    );
    let route = composition
        .content_verdict
        .get("route")
        .and_then(Value::as_str)
        .unwrap_or("unimplemented")
        .to_owned();

    if composition.resolution.targets.is_empty() {
        let (code, message) = composition
            .resolution
            .errors
            .first()
            .map(|reason| (reason.code.clone(), reason.message.clone()))
            .unwrap_or_else(|| {
                (
                    "NO_DESTINATIONS".to_owned(),
                    "No destination was resolved for this post.".to_owned(),
                )
            });
        return LiveOutcome::NoDestinations { code, message };
    }

    // ── 2. The posting window, as a side effect ────────────────────────────
    let defer_context = DeferContext {
        config_dir: context.config_dir,
        env: context.env,
        posting_paused_in_config: context.host.posting_paused(),
        now: context.now.clone(),
        now_ms: context.now_ms,
    };
    if let Some(verdict) = defer_manual_post(&defer_context, request, &route) {
        return LiveOutcome::Window(verdict);
    }

    // ── 3. The pre-upload refusals ─────────────────────────────────────────
    if !composition.refusal_blockers.is_empty() {
        return LiveOutcome::Refused {
            blockers: composition
                .refusal_blockers
                .iter()
                .map(|issue| issue.message.clone())
                .collect(),
            content: composition.content_verdict.clone(),
        };
    }

    // ── 4. The pipeline's plan and confirm ─────────────────────────────────
    let content_hash = content_identity(request, &route);
    let video_id = video_id_for(request, &route);
    let measurements: Vec<MediaMeasurement> = request
        .media_paths
        .iter()
        .map(|path| measure(path))
        .collect();
    let mut pipeline_request = RouteRequest::new(measurements, request.body.clone());
    if let Some(content_type) = request.content_type.clone() {
        pipeline_request = pipeline_request.with_content_type(content_type);
    }
    let capabilities: Vec<DestinationCapability> = composition
        .resolution
        .targets
        .iter()
        .map(|platform| {
            let enabled = context.host.enabled(platform);
            let auth = context.host.auth(platform);
            DestinationCapability::built_in(platform, enabled, auth.ready)
                .unwrap_or_else(|| DestinationCapability::undeclared(platform, enabled, auth.ready))
                .with_auth_detail(auth.detail)
        })
        .collect();

    let mut gate = match DualLedgerGate::open_at(context.config_dir, context.now_ms) {
        Ok(gate) => gate,
        Err(error) => {
            return LiveOutcome::Failed {
                code: "STATE_CORRUPT_FAIL_CLOSED".to_owned(),
                message: format!(
                    "the rate-limit ledger is unusable ({error}); refusing to publish without \
                     pacing"
                ),
            }
        }
    };
    let publishers = PublisherSet::new().with(publisher);
    let mut pipeline = Pipeline::new(&mut gate, publishers);
    let pipeline_plan = pipeline.plan(&pipeline_request, &capabilities);

    let mut publication = PublicationContent::new(content_hash.clone(), request.body.clone())
        .with_media(
            request
                .media_paths
                .iter()
                .map(|path| MediaRef::new(path.clone(), String::new()))
                .collect(),
        );
    for (platform, over) in &request.caption_for {
        if let Some(text) = &over.text {
            publication = publication.with_caption_for(platform.clone(), text.clone());
        }
    }
    let mut confirmed = match pipeline.confirm(&pipeline_plan, &publication) {
        Ok(confirmed) => confirmed,
        Err(error) => {
            return LiveOutcome::Failed {
                code: "CONFIRM_REFUSED".to_owned(),
                message: error.to_string(),
            }
        }
    };

    // A destination the plan would publish to but this engine has no adapter for
    // is a preflight refusal, not a half-executed plan.
    let unsupported: Vec<String> = confirmed
        .destinations()
        .iter()
        .filter(|record| record.intent().is_some())
        .map(|record| record.platform().to_owned())
        .filter(|platform| !PUBLISHABLE.contains(&platform.as_str()))
        .collect();
    if !unsupported.is_empty() {
        return LiveOutcome::Failed {
            code: "DESTINATION_NOT_IMPLEMENTED".to_owned(),
            message: format!(
                "this engine can publish to {} only; {} would need an adapter that does not \
                 exist yet, so nothing was published",
                PUBLISHABLE.join(", "),
                unsupported.join(", ")
            ),
        };
    }

    // ── 5. Journal the plan, then publish ──────────────────────────────────
    let journal = PlanJournal::open(context.config_dir);
    if let Err(error) = journal.confirm(&confirmed, context.now_ms) {
        return LiveOutcome::Failed {
            code: "JOURNAL_WRITE_FAILED".to_owned(),
            message: format!("the plan could not be journalled, so nothing was published: {error}"),
        };
    }
    // Re-read: a record already on disk is the truth about what has been
    // attempted, so a resumed plan does not reset.
    if let Ok(Some(stored)) = journal.load(confirmed.plan_id()) {
        confirmed = stored;
    }

    let mut sink = match StateDocumentSink::open(
        context.config_dir,
        &video_id,
        &request.body,
        &content_hash,
    ) {
        Ok(sink) => sink,
        Err(error) => {
            return LiveOutcome::Failed {
                code: "STATE_WRITE_FAILED".to_owned(),
                message: format!(
                    "state.json could not be opened, so nothing was published: {error}"
                ),
            }
        }
    };
    let mut journal_sink = JournalSink::new(journal.clone());

    // Two sinks, one pipeline: the journal records the attempt lease and the
    // standing outcome, `state.json` records the facts the platform confirmed.
    let mut composite = CompositeSink {
        journal: &mut journal_sink,
        state: &mut sink,
    };
    let account = (context.account)("bluesky");
    let report = pipeline
        .publish(
            &mut confirmed,
            PublishContext {
                now_ms: context.now_ms,
                account: &account,
                owner: context.owner,
                state: Some(&mut composite),
            },
        )
        .await;

    let report = match report {
        Ok(report) => report,
        Err(error) => return publish_error(error),
    };

    let states = destination_states(&report, &composition);
    let status = outcome_state(&states);
    LiveOutcome::Published {
        composition: Box::new(composition),
        report: Box::new(report),
        states,
        status,
        video_id,
        rate_limits: gate.recorded().to_vec(),
        cooldown_write_error: gate.cooldown_write_error().map(str::to_owned),
    }
}

/// The pipeline's own error, as a live outcome.
fn publish_error(error: PublishError) -> LiveOutcome {
    let code = match &error {
        PublishError::DestinationLeased { .. } => "DESTINATION_LEASED",
        PublishError::NoPublisher { .. } => "DESTINATION_NOT_IMPLEMENTED",
        PublishError::Claim(_) => "CLAIM_REFUSED",
    };
    LiveOutcome::Failed {
        code: code.to_owned(),
        message: error.to_string(),
    }
}

/// The limits ledger, opened read-only for the composition's advisory gate.
///
/// The composition asks the policy a question so the report can name a cooldown
/// the live gate would hit; the *claiming* gate is the one that publishes. This
/// keeps the dry run's "writes nothing" property for the composition half.
fn read_only_limits(dir: &Path, now_ms: i64) -> xpst_limits::LimitsStore {
    let path = dir.join(xpst_limits::store::STATE_FILE_NAME);
    match std::fs::read(&path) {
        Ok(bytes) => xpst_limits::LimitsStore::read_only_at(&bytes, now_ms),
        Err(_) => xpst_limits::LimitsStore::empty_at(now_ms),
    }
}

/// A `MediaMeasurement` from the file's metadata, without probing it.
fn measure(path: &str) -> MediaMeasurement {
    let expanded = xpst_config::expand_home(path);
    let path_buf = Path::new(&expanded);
    let metadata = std::fs::metadata(path_buf).ok();
    let container = path_buf
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .unwrap_or_default();
    MediaMeasurement {
        container,
        size_bytes: metadata.as_ref().map(std::fs::Metadata::len),
        name: Some(path.to_owned()),
        duration_s: None,
        width: None,
        height: None,
        video_codec: None,
        has_audio: false,
    }
}

/// Both sinks, in the order the pipeline calls them.
///
/// The journal first (it is the durable lease record), then `state.json` (the
/// facts the platform confirmed). A failure in either is reported on the
/// destination entry and never rewrites the outcome.
struct CompositeSink<'a> {
    journal: &'a mut JournalSink,
    state: &'a mut StateDocumentSink,
}

impl xpst_pipeline::pipeline::StateSink for CompositeSink<'_> {
    fn record(
        &mut self,
        plan_id: &str,
        now_ms: i64,
        record: &xpst_pipeline::intent::DestinationRecord,
    ) -> Result<(), xpst_pipeline::pipeline::StateWriteError> {
        self.journal.record(plan_id, now_ms, record)?;
        self.state.record(plan_id, now_ms, record)
    }

    fn claim(
        &mut self,
        plan_id: &str,
        now_ms: i64,
        record: &xpst_pipeline::intent::DestinationRecord,
    ) -> Result<(), xpst_pipeline::pipeline::StateWriteError> {
        self.journal.claim(plan_id, now_ms, record)
    }
}

/// The per-destination states, in the shipped vocabulary.
///
/// `classify_upload_result`'s mapping, from the pipeline's outcomes: a publish is
/// `posted`, a dedupe no-op is `posted` (the content is live), a deferral is
/// `deferred`, a refusal is `refused_visibility` when the plan refused the
/// visibility and `unsupported_format` otherwise, an unconfirmed attempt is
/// `pending`, and a failure is `failed`.
#[must_use]
pub fn destination_states(report: &PlanReport, composition: &Composition) -> Vec<Value> {
    let refused_visibility: Vec<String> = composition
        .route_plan
        .destinations
        .iter()
        .filter(|item| item.state == xpst_core::visibility::REFUSED_VISIBILITY_STATE)
        .map(|item| item.platform.clone())
        .collect();
    report
        .entries()
        .iter()
        .map(|entry| {
            let state = state_word(entry, &refused_visibility);
            json!({
                "platform": entry.platform,
                "state": state,
                "reason": reason_for(entry),
                "is_failure": state == "failed",
                "resume_after": resume_after(entry),
                "connect_command": Value::Null,
            })
        })
        .collect()
}

fn state_word(entry: &DestinationReport, refused_visibility: &[String]) -> &'static str {
    match entry.outcome.as_ref() {
        Some(DestinationOutcome::Published(_) | DestinationOutcome::SkippedDuplicate(_)) => {
            "posted"
        }
        Some(DestinationOutcome::Deferred(_)) => "deferred",
        Some(DestinationOutcome::Refused(_)) => {
            if refused_visibility.contains(&entry.platform) {
                "refused_visibility"
            } else {
                "unsupported_format"
            }
        }
        Some(DestinationOutcome::Unconfirmed(_)) => "pending",
        Some(DestinationOutcome::Failed(_)) => "failed",
        None => "pending",
    }
}

fn reason_for(entry: &DestinationReport) -> Value {
    match entry.outcome.as_ref() {
        Some(DestinationOutcome::Published(_) | DestinationOutcome::SkippedDuplicate(_)) | None => {
            Value::Null
        }
        Some(DestinationOutcome::Deferred(deferred)) => Value::String(deferred.detail.clone()),
        Some(DestinationOutcome::Refused(refused)) => Value::String(refused.detail.clone()),
        Some(DestinationOutcome::Unconfirmed(unconfirmed)) => {
            Value::String(unconfirmed.detail.clone())
        }
        Some(DestinationOutcome::Failed(failed)) => Value::String(failed.detail.clone()),
    }
}

fn resume_after(entry: &DestinationReport) -> Value {
    match entry.outcome.as_ref() {
        Some(DestinationOutcome::Deferred(deferred)) => {
            Value::String(crate::defer::iso_from_ms_public(deferred.resume_after_ms))
        }
        _ => Value::Null,
    }
}

/// `outcome_state`: one word for the whole run.
#[must_use]
pub fn outcome_state(states: &[Value]) -> String {
    if states.is_empty() {
        return "failed".to_owned();
    }
    let words: Vec<&str> = states
        .iter()
        .filter_map(|state| state.get("state").and_then(Value::as_str))
        .collect();
    let posted = words.iter().filter(|word| **word == "posted").count();
    let failed = words.iter().filter(|word| **word == "failed").count();
    let refused = words
        .iter()
        .filter(|word| matches!(**word, "unsupported_format" | "refused_visibility"))
        .count();
    let deferred = words.iter().filter(|word| **word == "deferred").count();
    let skipped = words
        .iter()
        .filter(|word| **word == "skipped_unconnected")
        .count();
    if posted > 0 {
        return if failed > 0 || refused > 0 {
            "partial".to_owned()
        } else {
            "posted".to_owned()
        };
    }
    if deferred == words.len() {
        return "deferred".to_owned();
    }
    if skipped == words.len() {
        return "skipped".to_owned();
    }
    if refused > 0 && failed == 0 {
        return "refused".to_owned();
    }
    "failed".to_owned()
}

/// The plan state the pipeline computed, for a caller that wants it.
#[must_use]
pub fn plan_state(report: &PlanReport) -> PlanState {
    report.state()
}

/// The `{platform: caption}` map a run actually sent, for the payload.
#[must_use]
pub fn sent_captions(confirmed: &ConfirmedPlan) -> BTreeMap<String, String> {
    confirmed
        .destinations()
        .iter()
        .filter_map(|record| {
            record
                .intent()
                .map(|intent| (record.platform().to_owned(), intent.caption.clone()))
        })
        .collect()
}
