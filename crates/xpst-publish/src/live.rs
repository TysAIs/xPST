//! The live publish: one request → the plan → the posting window → the
//! pipeline → the provider → `state.json`, in the order that keeps the account
//! safe.
//!
//! This is the composition tranche 4 stopped short of. It owns no decision of
//! its own; it calls, in the shipped engine's order:
//!
//! 1. **The destination set** (`resolve_targets`, never an implied "all") and the
//!    one content verdict — the same values the dry run reports, so the two
//!    surfaces cannot disagree about what was asked for.
//! 2. **The pre-upload refusals** — a content blocker (a video to a text-only
//!    destination) is refused before anything else happens, exactly as
//!    `cli.py::post` does at `if refusal_blockers:`.
//! 3. **The plan** (`build_route_plan`), which answers the question the window
//!    needs: *would anything publish?* A destination that is disabled is
//!    `skipped_unconnected` and one that cannot take the format is
//!    `unsupported_format`; neither is attempted, and neither is queued.
//! 4. **The posting window, as a side effect** ([`crate::defer`]): outside
//!    08:00–23:00 local, with at least one destination the plan would publish
//!    to, the post is queued (or refused, on a paused deployment) and nothing is
//!    published. This happens *before* the adapter is built, as Python does, so
//!    a deferred post never touches a provider — and a post nothing could
//!    publish is never queued.
//! 5. **The pipeline's plan → confirm → publish** ([`xpst_pipeline::Pipeline`]),
//!    with the **claiming** gate ([`crate::gate::DualLedgerGate`]) and the real
//!    [`crate::state_sink::StateDocumentSink`]. The pipeline owns the order
//!    (limits decision → provider call → honest outcome → state write) and the
//!    retry budget; this module only supplies the seams.
//! 6. **The report**, in the shape the surface serves.
//!
//! ## What is deliberately different from the dry run
//!
//! * The gate **claims**. A dry run asks the advisory path so it writes nothing;
//!   a live publish that used the advisory path would post without recording a
//!   slot, which is how an account gets limited.
//! * The plan is **journalled** (`plans/<plan-id>.json`) before the first
//!   provider call, so a crash mid-publish resumes instead of re-publishing —
//!   and only when something is actually about to be attempted.
//! * A destination with no registered publisher is a preflight refusal
//!   (`NoPublisher`) rather than a half-executed plan.
//!
//! ## What is deliberately the same
//!
//! * `--visibility` still has no default (design risk #8). Bluesky has no
//!   per-post visibility mode at all, so it is an ADVISE destination: the post
//!   publishes and the plan says PUBLIC.
//! * An unconfirmed attempt is its own outcome (design risk #6): it keeps the
//!   lease, is reconciled before any retry, and is never counted as a post or as
//!   a failure.
//! * A missing credential is a **per-destination auth failure**, not a preflight
//!   refusal: the shipped engine builds its uploader, the uploader raises
//!   `BLUESKY_NOT_CONFIGURED`, and the run reports one failed row and exits 3.
//!   Refusing before the plan would change the document and the exit code.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use xpst_core::ingest::DestinationCapability;
use xpst_core::plan::{DestinationState, MediaMeasurement, RouteRequest};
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
/// Tranche 5 proved the seam on Bluesky (the reference provider: no browser, no
/// developer app, a real read-back and delete, and a content-derived record key
/// that makes a retry idempotent). Tranche 6 adds the two providers whose
/// clients are the most mature in the tree — YouTube and X — which are also the
/// first two whose ids are minted server-side. A destination outside this set is
/// reported `unavailable` with the reason, never silently dropped and never
/// attempted.
pub const PUBLISHABLE: [&str; 4] = ["bluesky", "instagram", "x", "youtube"];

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
    /// The adapters this run may publish through, keyed by platform id.
    ///
    /// A caller that has no adapter for a destination the plan would publish to
    /// gets the `DESTINATION_NOT_IMPLEMENTED` refusal, exactly as before — the
    /// set is what makes "this engine can publish to N destinations" a fact
    /// rather than a list of names. The live surfaces build it from the
    /// credential store; a test builds it from a scripted transport.
    pub adapters:
        &'a dyn Fn(&str) -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>>,
    /// Whether the posting window may QUEUE this post instead of publishing it.
    ///
    /// The shipped engine has two window behaviours, and they are not the same
    /// document:
    ///
    /// * the **manual** surfaces (`post`, `xpst_post`) call
    ///   `defer_manual_post_to_schedule` first, so outside 08:00–23:00 the post
    ///   is queued and reported `deferred` (exit 0);
    /// * the **batch** surfaces (`run`, `watch`, `backfill`, `failures retry`,
    ///   `schedule run`) never defer — `check_and_post` → `_process_video`,
    ///   `engine.backfill` and `execute_failure_retry` all reach
    ///   `upload_to_platform` with `ignore_window=False`, so the anti-bot gate
    ///   answers `Outside posting hours (8am-11pm), deferred` as a FAILED row
    ///   (exit 10) and nothing is queued.
    ///
    /// A batch command that queued instead published a `schedule.json` the
    /// shipped engine never writes, reported `video_id: null` with no
    /// destination rows, and exited 10 for a different reason.
    pub defer_outside_window: bool,
}

/// What a live run did.
#[derive(Clone)]
pub enum LiveOutcome {
    /// The deployment is paused: nothing was fetched, planned, queued or
    /// published.
    ///
    /// This is the FIRST thing a live publish asks, ahead of the destination
    /// set, the content verdict, the plan and the posting window, so a paused
    /// deployment cannot publish through any surface — and cannot publish during
    /// the day, which is what the old order (window first, pause second) allowed.
    Paused {
        /// Why the deployment is paused (`XPST_POSTING_PAUSED is set`, …).
        reason: String,
        /// The sentence the surface prints.
        message: String,
    },
    /// The posting window queued the post (or refused it on a paused deployment).
    Window(WindowVerdict),
    /// The request was refused before any uploader would run.
    Refused {
        /// The refusal sentences, in the order the shipped engine reports them.
        blockers: Vec<String>,
        /// The content verdict, for the payload.
        content: Value,
        /// The destinations the request named, in request order.
        platforms: Vec<String>,
        /// The caption the request carried.
        caption: String,
    },
    /// The plan resolved to no destination at all.
    NoDestinations { code: String, message: String },
    /// The plan says nothing will publish (every destination is unconnected or
    /// cannot take this format). Not a failure: the shipped engine reports the
    /// plan's own rows and exits 0 when every one of them is a skip.
    NothingToPublish {
        composition: Box<Composition>,
        /// The per-destination states, in the shipped vocabulary.
        states: Vec<Value>,
        /// `skipped`, `refused` or `failed`.
        status: String,
        /// The `video_id` the shipped engine would have keyed on
        /// (`<content_type>-plan`).
        video_id: String,
        /// The caption the request carried.
        caption: String,
        /// The instant the run was evaluated at, so a report can render a
        /// remediation hint without re-reading a clock.
        now_ms: i64,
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
        /// The caption the request carried (the whole body, not a preview).
        caption: String,
        /// The copy each attempted destination actually received, when a
        /// per-destination override was sent.
        captions: BTreeMap<String, String>,
        /// The rate limits this run recorded, for the payload.
        rate_limits: Vec<crate::gate::RecordedHit>,
        /// The cooldown-ledger write failure, if any.
        ///
        /// Also carries a `state.json` write failure from the run's final
        /// `save()` — the shipped `post_manual` ends with `self.state.save()`,
        /// so a batch attempt always materialises the document, and a write
        /// that fails is reported rather than swallowed.
        cooldown_write_error: Option<String>,
        /// The instant the run was evaluated at, so a report can render a
        /// provider's `Retry-After` without re-reading a clock.
        now_ms: i64,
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

/// The `source_platform` a record this publish creates carries.
///
/// The shipped engine passes the source it fetched from
/// (`_process_video(video, source)` → `upload_to_platform(source_platform=
/// source)`), so a `run` record says `tiktok`; a manual post (`post`,
/// `xpst_post`, `backfill`, `failures retry`) says `local`. `backfill`'s source
/// filter reads this field, so a record that always said `local` was invisible
/// to `xpst_backfill {"source": "tiktok"}`.
///
/// The bidirectional cycle is the exception the shipped engine makes: it keys on
/// the COMPOSITE id and `mark_cross_posted` derives `source_platform` from the
/// key's prefix, so `tiktok:111` records `tiktok`.
#[must_use]
pub fn source_platform(request: &PostRequest) -> String {
    if let Some(stated) = request.source_platform.as_deref() {
        return stated.to_string();
    }
    // A batch command keys on the SOURCE's own id (`111`), and the shipped
    // `_record_failure_inner` creates the record for a failed attempt with
    // `source_platform: ""` — it does not know the source. Only the composite
    // `source:video_id` a bidirectional post keys on carries its source in the
    // prefix (`mark_cross_posted` derives it that way).
    match request.record_id.as_deref() {
        Some(record_id) => record_id
            .split_once(':')
            .map(|(prefix, _)| prefix.to_string())
            .unwrap_or_default(),
        None => "local".to_string(),
    }
}

/// `compute_caption_hash(caption)`: the normalized caption's SHA-256, first 16
/// hex characters.
///
/// `src/xpst/utils/content_hash.py` normalizes with `" ".join(caption.lower()
/// .split())` — whitespace runs collapse to one space and the ends are trimmed —
/// then hashes the UTF-8 bytes. `Monitor.check_all_sources` uses it as the
/// bidirectional cycle's dedupe key, so a Rust bidirectional run must compute
/// the same value the shipped engine would.
#[must_use]
pub fn compute_caption_hash(caption: &str) -> String {
    let normalized = caption
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ");
    let digest = Sha256::digest(normalized.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `captions_are_similar(a, b, threshold)`: Jaccard word overlap.
#[must_use]
pub fn captions_are_similar(a: &str, b: &str, threshold: f64) -> bool {
    let words = |text: &str| -> std::collections::BTreeSet<String> {
        text.to_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect()
    };
    let left = words(a);
    let right = words(b);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    let union: std::collections::BTreeSet<&String> = left.union(&right).collect();
    if union.is_empty() {
        return false;
    }
    let intersection = left.intersection(&right).count();
    (intersection as f64) / (union.len() as f64) >= threshold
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

/// Run one live publish with a single Bluesky adapter.
///
/// The adapter is registered into the pipeline's [`PublisherSet`] here, so there
/// is exactly one composition path. Kept as a convenience for the tranche-5
/// tests and for a caller that only ever publishes to Bluesky; the multi-provider
/// path is [`publish_live_with`].
pub async fn publish_live<T>(
    context: &LiveContext<'_>,
    request: &PostRequest,
    publisher: &BlueskyPublisher<T>,
) -> LiveOutcome
where
    T: xpst_provider_bluesky::BlueskyTransport + Clone + 'static,
{
    let adapters =
        |platform: &str| -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
            (platform == crate::bluesky::PLATFORM).then(|| {
                Box::new(publisher.clone())
                    as Box<dyn xpst_pipeline::provider::DestinationPublisher>
            })
        };
    let context = LiveContext {
        host: context.host,
        config_dir: context.config_dir,
        env: context.env,
        now_ms: context.now_ms,
        now: context.now.clone(),
        account: context.account,
        owner: context.owner,
        shape: context.shape,
        adapters: &adapters,
        defer_outside_window: context.defer_outside_window,
    };
    publish_live_with(&context, request).await
}

/// The live publish, with the adapters the caller supplies.
///
/// The shipped engine builds its uploader after the window and after the plan, so
/// a missing credential is the uploader's own failure (`BLUESKY_NOT_CONFIGURED`,
/// `YOUTUBE_AUTH_EXPIRED`, `X_API_V2_NOT_CONFIGURED`) — one failed destination
/// row, exit 3 — and not a preflight refusal with a different document. The
/// adapter factory is therefore called **after** the window and the plan, and
/// only for a destination that is actually about to be attempted.
///
/// A destination the plan would publish to but the factory has no adapter for is
/// the `DESTINATION_NOT_IMPLEMENTED` refusal, exactly as before: the set of
/// adapters is what makes "this engine can publish to N destinations" a fact.
pub async fn publish_live_with(context: &LiveContext<'_>, request: &PostRequest) -> LiveOutcome {
    // ── 0. The pause, before anything else ─────────────────────────────────
    //
    // A paused deployment publishes nothing. This is asked FIRST — ahead of the
    // destination set, the content verdict, the plan and the posting window —
    // because the pause used to live inside the manual deferral, behind
    // `window.is_open()`, so it was unreachable during 08:00-23:00 and the
    // manual surfaces never asked it at all. Nothing below this line runs on a
    // paused deployment: no provider is built, no plan is journalled, no
    // `state.json` is written, and no schedule entry is queued.
    let pause_reason =
        crate::window::posting_pause_reason(context.env, context.host.posting_paused());
    if !pause_reason.is_empty() {
        return LiveOutcome::Paused {
            message: format!(
                "Posting is paused ({pause_reason}): nothing was fetched, queued or published. \
                 Clear the pause to publish again."
            ),
            reason: pause_reason,
        };
    }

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

    // ── 2. The pre-upload refusals ─────────────────────────────────────────
    //
    // `cli.py::post` refuses a content blocker before it builds an engine, before
    // it asks the window and before it plans: a video to a text-only destination
    // is refused with the refusal envelope, not queued and not attempted.
    // A batch surface is the exception, and it is the shipped one: the shipped
    // `post_manual` records a row per REQUESTED platform and asks the content
    // profile per destination (`_content_refusal`), so a video to a text-only
    // destination is a `UNSUPPORTED_FORMAT` ROW and the batch exits 10 — not a
    // whole-run refusal envelope. The manual surfaces keep the envelope.
    let plan_refused = crate::candidates::unsupported_destinations(&composition);
    if !composition.refusal_blockers.is_empty()
        && (context.defer_outside_window || plan_refused.is_empty())
    {
        return LiveOutcome::Refused {
            blockers: composition
                .refusal_blockers
                .iter()
                .map(|issue| issue.message.clone())
                .collect(),
            content: composition.content_verdict.clone(),
            platforms: composition.resolution.targets.clone(),
            caption: request.body.clone(),
        };
    }

    // ── 3. The plan: would anything publish? ───────────────────────────────
    //
    // The window's precondition is the shipped engine's `posting_targets`: a
    // destination the plan decided against is never queued, because a queue entry
    // for a destination that cannot take the content can only fail when it fires.
    //
    // A BATCH surface is the exception, and it is the shipped one: `post_manual`
    // records a row per REQUESTED platform and asks whether an uploader exists
    // (`engine.py:832-836`), so a request whose every destination is unconnected
    // still produces a `CrossPostResult` with `skipped_unconnected_result` rows —
    // a document, not a `-plan` placeholder. The manual surfaces keep the plan
    // document (`post` reports the plan it evaluated).
    let posting_targets = composition.route_plan.posting_destinations();
    // A plan whose every destination the content profile refuses
    // (`_content_refusal`, `engine.py:143`) is a DOCUMENT, not a placeholder:
    // the shipped `post_manual` records one row per requested platform and
    // reports the format refusal. Serving `-plan` here dropped the row and made
    // the batch verdict read "no destination was attempted".
    if posting_targets.is_empty() && context.defer_outside_window {
        let states = plan_states(&composition);
        let status = outcome_state(&states);
        return LiveOutcome::NothingToPublish {
            video_id: format!("{}-plan", composition.detected_content_type),
            caption: request.body.clone(),
            composition: Box::new(composition),
            states,
            status,
            now_ms: context.now_ms,
        };
    }

    // ── 4. The posting window, as a side effect ────────────────────────────
    //
    // Only the MANUAL surfaces defer. A batch command reaches the shipped
    // `upload_to_platform` with `ignore_window=False`, so the anti-bot gate
    // answers `Outside posting hours (8am-11pm), deferred` as a FAILED row and
    // nothing is queued — see `LiveContext::defer_outside_window`.
    if context.defer_outside_window {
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
    }

    // ── 5. The pipeline's plan and confirm ─────────────────────────────────
    let content_hash = content_identity(request, &route);
    // The record key: the caller's own id when it has one (a batch command keys
    // on the SOURCE's `video_id`, which is what `filter_new` asks about), else
    // the manual-post rule.
    let video_id = request
        .record_id
        .clone()
        .unwrap_or_else(|| video_id_for(request, &route));
    let measurements: Vec<MediaMeasurement> = request
        .media_paths
        .iter()
        .map(|path| measure(path))
        .collect();
    // The per-post mode (`--shorts`/`--long`, MCP `video_mode`) is frozen into
    // every intent: the adapter resolves it against the probe, and a resumed
    // plan publishes with the mode the human confirmed.
    let requested_mode = request.video_mode.as_deref().and_then(|raw| {
        match raw.trim().to_ascii_lowercase().as_str() {
            "shorts" => Some(xpst_core::envelope::VideoMode::Shorts),
            "long" => Some(xpst_core::envelope::VideoMode::Long),
            _ => None,
        }
    });
    let mut pipeline_request = RouteRequest::new(measurements, request.body.clone());
    if let Some(content_type) = request.content_type.clone() {
        pipeline_request = pipeline_request.with_content_type(content_type);
    }
    // The per-post mode (`--shorts`/`--long`, MCP `video_mode`) is the route
    // planner's own input: without it the planner asks the probe, and an
    // unmeasurable file is refused with `YOUTUBE_MODE_UNMEASURABLE` before the
    // adapter is ever built.
    if let Some(mode) = requested_mode {
        pipeline_request = pipeline_request.with_mode(mode);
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

    // A plan whose every destination the content profile refuses
    // (`_content_refusal`, `engine.py:143`) is a DOCUMENT, not a placeholder:
    // the shipped `post_manual` records one row per requested platform and
    // reports the format refusal. Serving `-plan` here dropped the row and made
    // the batch verdict read "no destination was attempted".
    if posting_targets.is_empty() && !plan_refused.is_empty() && !context.defer_outside_window {
        let mut report =
            xpst_pipeline::pipeline::PlanReport::from_entries("unsupported", Vec::new());
        crate::candidates::merge_plan_destinations(&mut report, &composition);
        let states = destination_states(&report, &composition, &gate, context.now_ms);
        let status = outcome_state(&states);
        return LiveOutcome::Published {
            composition: Box::new(composition),
            report: Box::new(report),
            states,
            status,
            video_id,
            caption: request.body.clone(),
            captions: std::collections::BTreeMap::new(),
            rate_limits: Vec::new(),
            cooldown_write_error: None,
            now_ms: context.now_ms,
        };
    }

    let mut publication = PublicationContent::new(content_hash.clone(), request.body.clone())
        .with_media(
            request
                .media_paths
                .iter()
                .map(|path| MediaRef::new(path.clone(), String::new()))
                .collect(),
        )
        // `--visibility` has no default (design risk #8): `None` is "nothing was
        // requested", which is not `"public"`. The frozen intent carries it so a
        // resumed plan publishes with the level the human confirmed.
        .with_visibility(request.visibility.clone())
        .with_mode(requested_mode);
    for (platform, over) in &request.caption_for {
        if let Some(text) = &over.text {
            publication = publication.with_caption_for(platform.clone(), text.clone());
        }
    }

    // The plan and the frozen intents need no adapter: `plan` is the route
    // planner and `confirm` freezes the request. The adapter is built after both,
    // so a credential problem is the uploader's own failure.
    let mut confirmed = {
        let publishers = PublisherSet::new();
        let pipeline = Pipeline::new(&mut gate, publishers);
        let pipeline_plan = pipeline.plan(&pipeline_request, &capabilities);
        match pipeline.confirm(&pipeline_plan, &publication) {
            Ok(confirmed) => confirmed,
            Err(error) => {
                // A plan whose every destination the content profile refuses
                // (`_content_refusal`) is not a broken request: the shipped
                // `post_manual` records one row per requested platform and
                // reports the format refusal. Serving `CONFIRM_REFUSED` dropped
                // the row and named a different code.
                let refused: Vec<String> =
                    crate::candidates::unsupported_destinations(&composition);
                if !refused.is_empty() {
                    let mut report = xpst_pipeline::pipeline::PlanReport::from_entries(
                        "unsupported",
                        Vec::new(),
                    );
                    crate::candidates::merge_plan_destinations(&mut report, &composition);
                    let states = destination_states(&report, &composition, &gate, context.now_ms);
                    let status = outcome_state(&states);
                    // No destination was attempted, so no destination was
                    // handed a caption: the shipped `post_manual` records
                    // `result.captions` only for the destinations it reached.
                    let captions = std::collections::BTreeMap::new();
                    return LiveOutcome::Published {
                        composition: Box::new(composition),
                        report: Box::new(report),
                        states,
                        status,
                        video_id,
                        caption: request.body.clone(),
                        captions,
                        rate_limits: Vec::new(),
                        cooldown_write_error: None,
                        now_ms: context.now_ms,
                    };
                }
                return LiveOutcome::Failed {
                    code: "CONFIRM_REFUSED".to_owned(),
                    message: error.to_string(),
                };
            }
        }
    };

    // The shipped `_process_video` asks `state.is_video_posted` BEFORE it builds
    // an uploader: a destination that already carries this post is recorded
    // `already_posted` (success, no provider call) and the run moves on. Without
    // this the Rust engine re-attempted a destination the shipped engine skips —
    // a failed row for a post that is already live, and a different `state.json`.
    let already_posted: Vec<String> = {
        let state = xpst_state::status::effective_state(context.config_dir);
        confirmed
            .destinations()
            .iter()
            .filter(|record| record.intent().is_some())
            .map(|record| record.platform().to_owned())
            .filter(|platform| {
                state
                    .get("posted_videos")
                    .and_then(|videos| videos.get(&video_id))
                    .and_then(|video| video.get("posted_to"))
                    .and_then(|posted| posted.get(platform))
                    .is_some_and(|entry| {
                        !xpst_state::PostEntry::value_is_empty(entry)
                            && xpst_state::PostEntry::value_is_live(entry)
                    })
            })
            .collect()
    };
    let already_posted_indexes: Vec<usize> = confirmed
        .destinations()
        .iter()
        .enumerate()
        .filter(|(_, record)| already_posted.contains(&record.platform().to_owned()))
        .map(|(index, _)| index)
        .collect();
    for index in already_posted_indexes {
        confirmed.settle_already_posted(index);
    }

    // A destination the plan would publish to but this engine has no adapter for
    // is a preflight refusal, not a half-executed plan. The factory is asked
    // once per destination here (it is cheap: it reads a credential and builds a
    // client), and the answers are kept so the pipeline is handed exactly the
    // adapters this run will use.
    //
    // A destination this engine can publish to whose adapter could not be built
    // (a missing credential) is **that destination's** failure, not a preflight
    // refusal and not a failure of the others: the shipped engine builds one
    // uploader per platform, the uploader raises, and the run reports one failed
    // row per affected destination while every other destination still
    // publishes. The sentence is recorded per platform and handed to the
    // pipeline, which settles only that destination.
    let mut built: Vec<Box<dyn xpst_pipeline::provider::DestinationPublisher>> = Vec::new();
    let mut build_failures: BTreeMap<String, String> = BTreeMap::new();
    // A destination the plan refused on its own merits (`_content_refusal`,
    // `engine.py:143`) is settled by the plan, not by the adapter factory: the
    // shipped engine never builds an uploader for it, so "this engine has no
    // adapter for threads" must not turn a per-destination format refusal into a
    // whole-run `DESTINATION_NOT_IMPLEMENTED` failure. The plan's own row is the
    // document (`merge_plan_destinations` completes the report with it).
    let plan_refused: Vec<String> = crate::candidates::unsupported_destinations(&composition);
    let unsupported: Vec<String> = confirmed
        .destinations()
        .iter()
        .filter(|record| record.intent().is_some())
        .map(|record| record.platform().to_owned())
        .filter(|platform| {
            if plan_refused.contains(platform) {
                return false;
            }
            if !PUBLISHABLE.contains(&platform.as_str()) {
                return true;
            }
            match (context.adapters)(platform) {
                Some(adapter) => {
                    built.push(adapter);
                    false
                }
                None => {
                    let store = xpst_auth::credentials::CredentialStore::new(context.config_dir);
                    build_failures.insert(
                        platform.clone(),
                        credential_message_for(platform, context.host.view(), &store, &route)
                            .unwrap_or_else(|| {
                                format!("{platform}: no credential is stored for this account")
                            }),
                    );
                    false
                }
            }
        })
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

    // ── 6. Journal the plan, then publish ──────────────────────────────────
    //
    // Only now: everything above can return without having reached a provider, and
    // a journal record for a plan that never ran is a stale lease a later run
    // would resume from.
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

    // A credential problem is the uploader's own failure, reported per
    // destination, not a preflight refusal: the shipped engine builds its
    // uploader, the uploader raises, and the run reports one failed row and
    // exits 3. The pipeline settles only the destinations whose adapter could
    // not be built; every other destination publishes normally.
    // A destination the shipped engine already recorded as posted is settled
    // BEFORE this branch: it needs no adapter, so a run whose only remaining
    // destination has no credential must not report the already-posted one as a
    // credential failure.
    let needs_adapter: Vec<String> = confirmed
        .destinations()
        .iter()
        .filter(|record| record.intent().is_some() && record.needs_work(context.now_ms))
        .map(|record| record.platform().to_owned())
        .collect();
    if !build_failures.is_empty() && built.is_empty() && !needs_adapter.is_empty() {
        // Nothing at all could be built: there is no pipeline to run, so the
        // report is assembled directly (the same rows the pipeline would have
        // settled, in the same order).
        // Only the destinations that still NEED an adapter are credential
        // failures: one the shipped engine already recorded as posted was
        // settled above and needs no uploader at all.
        let pending: BTreeMap<String, String> = confirmed
            .destinations()
            .iter()
            .filter(|record| record.intent().is_some() && record.needs_work(context.now_ms))
            .filter(|record| !plan_refused.contains(&record.platform().to_owned()))
            .map(|record| {
                let platform = record.platform().to_owned();
                let message = build_failures.get(&platform).cloned().unwrap_or_else(|| {
                    format!("{platform}: no credential is stored for this account")
                });
                (platform, message)
            })
            .collect();
        // The destinations the shipped engine already recorded as posted are
        // part of the same document: `_process_video` reports them
        // `already_posted` (success) alongside the rows that failed, in the
        // plan's own order.
        let mut entries: Vec<DestinationReport> = Vec::new();
        for record in confirmed.destinations() {
            if matches!(
                record.outcome(),
                Some(DestinationOutcome::SkippedDuplicate(_))
            ) {
                entries.push(DestinationReport::from_outcome(
                    record.platform().to_owned(),
                    DestinationOutcome::SkippedDuplicate(
                        xpst_pipeline::outcome::DuplicateOutcome {
                            existing_post_id: None,
                            detail: None,
                        },
                    ),
                ));
            } else if record.intent().is_some() && record.needs_work(0) {
                let platform = record.platform().to_owned();
                if plan_refused.contains(&platform) {
                    // The plan refused it on its own merits (`_content_refusal`):
                    // the shipped engine records that row and never builds an
                    // uploader, so it is not a credential failure.
                    let mut entry = DestinationReport::from_outcome(
                        platform.clone(),
                        crate::candidates::unsupported_format_outcome(
                            &platform,
                            &composition.detected_content_type,
                        ),
                    );
                    entry.attempted_this_run = false;
                    entries.push(entry);
                    continue;
                }
                let message = pending.get(&platform).cloned().unwrap_or_default();
                entries.push(DestinationReport::from_outcome(
                    platform.clone(),
                    DestinationOutcome::Failed(xpst_pipeline::outcome::FailedOutcome {
                        class: xpst_pipeline::outcome::FailureClass::Permanent,
                        code: xpst_pipeline::pipeline::credential_failure_code(&platform)
                            .to_owned(),
                        detail: message,
                        attempts: 0,
                        metadata: xpst_pipeline::pipeline::credential_failure_metadata_for(
                            &platform,
                            &request.body,
                            !request.media_paths.is_empty(),
                            &route,
                        ),
                        declared_retryable:
                            xpst_pipeline::pipeline::credential_failure_declares_retryable(
                                &platform,
                            ),
                    }),
                ));
            }
        }
        let mut report = PlanReport::from_entries(confirmed.plan_id(), entries);
        // `merge_plan_destinations`: every destination the plan decided against
        // is reported with its canonical state, so a format refusal is a row
        // (R3) rather than a silent drop — the shipped `post_manual` records one
        // row per requested platform.
        crate::candidates::merge_plan_destinations(&mut report, &composition);
        // The shipped engine records the copy each destination was handed
        // BEFORE the uploader runs, so a destination whose uploader then failed
        // still carries it.
        let captions = attempted_captions(&confirmed, &report, &composition.detected_content_type);
        // …and it records the FAILURE too (`mark_video_failed`), so the record
        // exists for an attempt that never published. Without this write a run
        // that failed every destination left no `state.json`, and `failures
        // retry` answered `VIDEO_NOT_FOUND` for the failure the engine had just
        // reported.
        let mut state_write_error = None;
        match StateDocumentSink::open(context.config_dir, &video_id, &request.body, &content_hash)
            .map(|sink| {
                sink.with_source_platform(source_platform(request))
                    .with_text_route(route == crate::defer::TEXT_ROUTE)
            }) {
            Ok(mut sink) => {
                for entry in report.entries() {
                    let detail = match &entry.outcome {
                        Some(DestinationOutcome::Failed(failed)) => failed.detail.as_str(),
                        _ => continue,
                    };
                    if let Err(error) = sink.record_failure(&entry.platform, detail) {
                        state_write_error = Some(error.to_string());
                    }
                }
                // A TEXT post records no failure, but the shipped
                // `CrossPostEngine.post_text` still ends with
                // `self.state.save()` — so the document is materialised with the
                // facts it already had. Skipping the write left the file absent
                // where the shipped engine left one.
                if route == crate::defer::TEXT_ROUTE {
                    if let Err(error) = sink.save() {
                        state_write_error = Some(error.to_string());
                    }
                }
            }
            Err(error) => state_write_error = Some(error.to_string()),
        }
        return LiveOutcome::Published {
            composition: Box::new(composition),
            report: Box::new(report),
            states: credential_failure_states(&confirmed, &build_failures),
            status: "failed".to_owned(),
            video_id,
            caption: request.body.clone(),
            captions,
            rate_limits: Vec::new(),
            cooldown_write_error: state_write_error,
            now_ms: context.now_ms,
        };
    }

    // The adapters, registered now — after the window and after the plan, as the
    // shipped engine builds its uploader.
    let mut publishers = PublisherSet::new();
    for adapter in &built {
        publishers.insert(adapter.as_ref());
    }
    let mut pipeline = Pipeline::new(&mut gate, publishers);

    let mut sink =
        match StateDocumentSink::open(context.config_dir, &video_id, &request.body, &content_hash)
            .map(|sink| {
                sink.with_source_platform(source_platform(request))
                    .with_text_route(route == crate::defer::TEXT_ROUTE)
            }) {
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
    let report = pipeline
        .publish(
            &mut confirmed,
            PublishContext {
                now_ms: context.now_ms,
                // The single-account fallback is the first destination's own
                // account; `account_for` is what the gate actually charges.
                account: &(context.account)("bluesky"),
                owner: context.owner,
                state: Some(&mut composite),
                account_for: Some(context.account),
                build_failures: &build_failures,
            },
        )
        .await;

    let report = match report {
        Ok(report) => report,
        Err(error) => return publish_error(error),
    };
    // `merge_plan_destinations`: every destination the plan decided against is
    // reported with its canonical state, so a requested-but-unconnected
    // destination is a row (R3) rather than a silent drop. The shipped
    // `post_manual` reaches the same document from the other side — it records a
    // row per requested platform and asks whether an uploader exists — and the
    // batch commands serve `_result_to_dict` over that result.
    let mut report = report;
    crate::candidates::merge_plan_destinations(&mut report, &composition);

    let states = destination_states(&report, &composition, &gate, context.now_ms);
    let status = outcome_state(&states);
    let captions = attempted_captions(&confirmed, &report, &composition.detected_content_type);
    // The shipped `CrossPostEngine.post_manual` ends with `self.state.save()`
    // whether or not anything published, and `StateStore.save()` writes the
    // in-memory document `_load()` already ran `_ensure_state_keys` over. So a
    // batch attempt ALWAYS leaves a `state.json` — a `schedule run` that fired
    // nothing still materialises one, and a legacy `health` section gains
    // `sources` at the END. Writing only when a mutation happened left the file
    // absent where the shipped engine left a document.
    let mut state_write_error = gate.cooldown_write_error().map(str::to_owned);
    if let Err(error) = sink.save() {
        state_write_error = Some(error.to_string());
    }
    LiveOutcome::Published {
        composition: Box::new(composition),
        report: Box::new(report),
        states,
        status,
        video_id,
        caption: request.body.clone(),
        captions,
        rate_limits: gate.recorded().to_vec(),
        cooldown_write_error: state_write_error,
        now_ms: context.now_ms,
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

/// A `MediaMeasurement` from the file's metadata and the media probe.
///
/// The probe is `xpst-media`'s, the same one the planner and the YouTube
/// adapter read, so the route plan and the uploader cannot disagree about what a
/// file is. A file the probe cannot read contributes only its size — which is
/// what Python's `measured_video_format` leaves behind (`None`, never a guess).
fn measure(path: &str) -> MediaMeasurement {
    let expanded = xpst_config::expand_home(path);
    let path_buf = Path::new(&expanded);
    let metadata = std::fs::metadata(path_buf).ok();
    let container = path_buf
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .unwrap_or_default();
    let probe = xpst_media::specs::probe(path_buf).ok();
    let duration_s = probe.as_ref().and_then(|probe| {
        probe.format.duration.as_ref().and_then(|value| {
            value
                .as_str()
                .and_then(|raw| raw.parse::<f64>().ok())
                .or_else(|| value.as_f64())
        })
    });
    let video_stream = probe.as_ref().and_then(|probe| {
        probe
            .streams
            .iter()
            .find(|stream| stream.codec_type.as_deref() == Some("video"))
    });
    let dimension = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value != 0)
    };
    MediaMeasurement {
        container,
        size_bytes: metadata.as_ref().map(std::fs::Metadata::len),
        name: Some(path.to_owned()),
        duration_s,
        width: video_stream.and_then(|stream| dimension(stream.width.as_ref())),
        height: video_stream.and_then(|stream| dimension(stream.height.as_ref())),
        video_codec: video_stream.and_then(|stream| stream.codec_name.clone()),
        has_audio: probe.as_ref().is_some_and(|probe| {
            probe
                .streams
                .iter()
                .any(|stream| stream.codec_type.as_deref() == Some("audio"))
        }),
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
/// `deferred`, a refusal is `skipped_unconnected` when the plan said the account
/// is not connected, `refused_visibility` when the plan refused the visibility,
/// and `unsupported_format` otherwise; an unconfirmed attempt is `pending`, and a
/// failure is `failed`.
#[must_use]
pub fn destination_states(
    report: &PlanReport,
    composition: &Composition,
    gate: &DualLedgerGate,
    now_ms: i64,
) -> Vec<Value> {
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
                "resume_after": resume_after(entry, gate, now_ms),
                "connect_command": connect_command(entry, state),
            })
        })
        .collect()
}

/// The plan's own rows, for a run that attempts nothing.
///
/// `merge_plan_destinations`: every destination the plan decided against is
/// reported with its canonical state, so an unconnected or unsupported
/// destination is never a silent drop and never a fabricated upload failure.
/// The reason is the plan's own sentence, prefixed with its code when the
/// sentence does not already carry it — `classify_upload_result`'s rule.
#[must_use]
pub fn plan_states(composition: &Composition) -> Vec<Value> {
    composition
        .route_plan
        .destinations
        .iter()
        .map(|item| {
            let state = item.state.as_str();
            // `merge_plan_destinations` builds the row from the engine's own
            // helper, so an unconnected destination carries
            // `skipped_unconnected_result`'s sentence — not the plan's
            // `PLATFORM_DISABLED: …` line, which is a different document.
            let reason = if state == "skipped_unconnected" {
                Value::String(format!(
                    "SKIPPED_UNCONNECTED: {} is not connected, so nothing was published there. \
                     Connect it with `xpst connect {}`.",
                    item.platform, item.platform
                ))
            } else if state == "unsupported_format" {
                // The shipped `unsupported_format_result` sentence, not the
                // planner's envelope-bearing one — but only for a destination
                // `_content_refusal` settles. A destination that implements the
                // format and is refused by its own uploader (Threads) keeps the
                // uploader's sentence.
                crate::candidates::unsupported_format_sentence(
                    &item.platform,
                    &composition.detected_content_type,
                )
                .map_or_else(|| Value::String(plan_reason(item)), Value::String)
            } else if item.reason.is_empty() {
                Value::Null
            } else {
                Value::String(plan_reason(item))
            };
            json!({
                "platform": item.platform,
                "state": state,
                "reason": reason,
                "is_failure": state == "failed",
                "resume_after": Value::Null,
                "connect_command": if state == "skipped_unconnected" {
                    Value::String(format!("xpst connect {}", item.platform))
                } else {
                    Value::Null
                },
            })
        })
        .collect()
}

/// The plan's refusal sentence, in `classify_upload_result`'s shape.
///
/// `merge_plan_destinations` renders `detail = reason if reason.startswith(code)
/// else f"{code}: {reason}"`, and the code is the first blocker's. A plan row
/// with no blocker keeps its bare reason.
fn plan_reason(item: &xpst_core::preflight::RouteDestination) -> String {
    let code = item
        .blockers
        .first()
        .map(|blocker| blocker.code.clone())
        .unwrap_or_default();
    if code.is_empty() || item.reason.starts_with(&code) {
        item.reason.clone()
    } else {
        format!("{code}: {}", item.reason)
    }
}

fn state_word(entry: &DestinationReport, refused_visibility: &[String]) -> &'static str {
    match entry.outcome.as_ref() {
        Some(DestinationOutcome::Published(_) | DestinationOutcome::SkippedDuplicate(_)) => {
            "posted"
        }
        // A provider rate limit is a FAILURE in the shipped engine's live
        // document (`BLUESKY_RATE_LIMITED`, `retryable: true`, exit 4), not a
        // deferral: the text path has no cooldown gate, so the uploader's own
        // failure is what the run reports. A pacing deferral (the gate's own
        // `Defer`) stays `deferred`.
        Some(DestinationOutcome::Deferred(deferred))
            if deferred.source == xpst_pipeline::outcome::DeferSource::RateLimit =>
        {
            "failed"
        }
        Some(DestinationOutcome::Deferred(_)) => "deferred",
        Some(DestinationOutcome::Refused(refused)) => match refused.source {
            // A limits refusal is a cooldown: the shipped engine reports it as
            // `deferred` with the instant it lifts, never as a format problem.
            xpst_pipeline::outcome::RefusalSource::Limits => "deferred",
            _ => match refused.plan_state {
                // The plan's own verdict survives: a disabled account is a
                // neutral skip (R3), not a format refusal.
                Some(DestinationState::SkippedUnconnected) => "skipped_unconnected",
                Some(DestinationState::RefusedVisibility) => "refused_visibility",
                _ if refused_visibility.contains(&entry.platform) => "refused_visibility",
                _ => "unsupported_format",
            },
        },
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

fn resume_after(entry: &DestinationReport, gate: &DualLedgerGate, now_ms: i64) -> Value {
    match entry.outcome.as_ref() {
        // A provider rate limit is a failure row in the shipped document, and a
        // failure row carries no resume instant — the `Retry-After` lives in the
        // uploader's metadata instead. A pacing deferral does carry one.
        Some(DestinationOutcome::Deferred(deferred))
            if deferred.source == xpst_pipeline::outcome::DeferSource::RateLimit =>
        {
            Value::Null
        }
        // A pacing deferral is the shipped `upload_to_platform` cooldown branch:
        // `resume_after` is the cooldown ledger's own `until_iso` (a NAIVE local
        // instant, `timespec="seconds"`), not the gate's instant rendered with an
        // offset. The two name the same moment; only the string differs, and the
        // string is part of the compared document.
        Some(DestinationOutcome::Deferred(deferred))
            if deferred.source == xpst_pipeline::outcome::DeferSource::Pacing =>
        {
            gate.cooldown_record(&entry.platform)
                .and_then(|record| record.get("until_iso"))
                .and_then(Value::as_str)
                .map_or_else(
                    || Value::String(crate::defer::iso_from_ms_public(deferred.resume_after_ms)),
                    |until| Value::String(until.to_owned()),
                )
        }
        Some(DestinationOutcome::Deferred(deferred)) => {
            Value::String(crate::defer::iso_from_ms_public(deferred.resume_after_ms))
        }
        // A limits refusal carries the instant its cooldown lifts, and the
        // shipped engine reports it on the same field. `retry_after_ms` is a
        // DURATION (the gate answers `until - now`), so the instant is
        // `now + retry_after_ms` — rendering the duration as an epoch instant
        // would name 1970. The shipped cooldown branch's own `resume_after`
        // (the ledger's `until_iso`) wins when the pipeline recorded it.
        Some(DestinationOutcome::Refused(refused))
            if refused.source == xpst_pipeline::outcome::RefusalSource::Limits =>
        {
            refused
                .metadata
                .get("resume_after")
                .and_then(Value::as_str)
                .map(|until| Value::String(until.to_owned()))
                .or_else(|| {
                    refused.retry_after_ms.map(|wait| {
                        Value::String(crate::defer::iso_from_ms_public(
                            now_ms.saturating_add(wait),
                        ))
                    })
                })
                .unwrap_or(Value::Null)
        }
        _ => Value::Null,
    }
}

fn connect_command(entry: &DestinationReport, state: &str) -> Value {
    if state == "skipped_unconnected" {
        Value::String(format!("xpst connect {}", entry.platform))
    } else {
        Value::Null
    }
}

/// `outcome_state`: one word for the whole run.
///
/// The shipped rule, verbatim: `posted` when something published and nothing
/// failed or was refused, `partial` when something published and something did
/// not, `deferred` when every destination is waiting, `skipped` when every one is
/// unconnected, `refused` when something was refused and nothing failed, and
/// `failed` otherwise. A `pending` row (an unconfirmed attempt) is not a skip and
/// not a deferral, so a run that may have published reads `failed` — never a
/// silent success.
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
///
/// The shipped engine records the copy each destination received, so a
/// per-destination override is visible in the outcome rather than only in the
/// request. Only destinations that were attempted appear.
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

/// Build the live adapter for one destination, from the credential sources the
/// shipped engine reads.
///
/// This is the ONE factory both live surfaces use, so the CLI and the MCP tool
/// cannot drift apart about which credential a destination needs:
///
/// * **Bluesky** — the handle (the encrypted store's `bluesky_identifier`, else
///   `accounts.bluesky.identifier`) and the app password.
/// * **YouTube** — the `google.oauth2.credentials` document the credential store
///   holds (`youtube_token`, the same entry `connect` writes), **refreshed** by
///   `yup-oauth2` when the access token has expired, exactly as the shipped
///   uploader refreshes it before uploading.
/// * **X** — the OAuth 1.0a quartet from `accounts.x` (`api_key`, `api_secret`,
///   `access_token`, `access_token_secret`), which is what the shipped `api_v2`
///   path reads.
///
/// `None` means "this destination's credential is missing": the composition root
/// turns that into the uploader's own sentence (`BLUESKY_NOT_CONFIGURED`,
/// `YOUTUBE_UPLOAD_ERROR: …`, `X_API_V2_NOT_CONFIGURED`) for **that**
/// destination, so the document and the exit code match the shipped engine and
/// the other destinations still publish.
pub fn build_live_adapter(
    view: &xpst_surface::config_view::ConfigView,
    config_dir: &Path,
    platform: &str,
) -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
    let store = xpst_auth::credentials::CredentialStore::new(config_dir);
    match platform {
        "bluesky" => {
            let service = view.python_text("bluesky", "service");
            let identifier = {
                let from_store = store.retrieve("bluesky_identifier").unwrap_or_default();
                if from_store.trim().is_empty() {
                    view.python_text("bluesky", "identifier")
                } else {
                    from_store
                }
            };
            let app_password = store.retrieve("bluesky_app_password").unwrap_or_default();
            crate::bluesky::live_publisher_persistent(
                &service,
                &identifier,
                &app_password,
                config_dir,
            )
            .ok()
            .map(|publisher| {
                Box::new(publisher) as Box<dyn xpst_pipeline::provider::DestinationPublisher>
            })
        }
        "youtube" => {
            let document = youtube_token_document(view, &store)?;
            // `accounts.youtube.video_mode` reaches the adapter: `auto` asks the
            // probe, `shorts`/`long` are the operator's standing choice. Without
            // it the adapter would always ask the probe, and a file it cannot
            // measure would be refused with `YOUTUBE_MODE_UNMEASURABLE` even
            // though the config already answered the question.
            let configured_mode = view.python_text("youtube", "video_mode");
            let configured_mode = if configured_mode.trim().is_empty() {
                "auto".to_owned()
            } else {
                configured_mode
            };
            crate::youtube::live_publisher_refreshing_with_mode(&document, &configured_mode).ok()
        }
        "x" => {
            let credentials = xpst_provider_x::Credentials::new(
                view.python_text("x", "api_key"),
                view.python_text("x", "api_secret"),
                view.python_text("x", "access_token"),
                view.python_text("x", "access_token_secret"),
            );
            let account = view.python_text("x", "username");
            let account = if account.trim().is_empty() {
                "default".to_owned()
            } else {
                account
            };
            crate::x::live_publisher(credentials, &account)
                .ok()
                .map(|publisher| {
                    Box::new(publisher) as Box<dyn xpst_pipeline::provider::DestinationPublisher>
                })
        }
        // Instagram is wired here rather than behind a `?` so a missing
        // credential produces a **configured-but-refusing** adapter: the
        // destination reports its own `NotConfigured` refusal and the siblings
        // in a multi-destination run still publish (`C-12`).
        "instagram" => {
            let user_id = instagram_user_id(view);
            let token = instagram_access_token(&store);
            Some(Box::new(crate::instagram::live_publisher(&user_id, &token))
                as Box<dyn xpst_pipeline::provider::DestinationPublisher>)
        }
        _ => None,
    }
}

/// Build the live deleter for one destination, or `None` when its
/// credential is missing (C10b).
///
/// The delete twin of [`build_live_adapter`]: the SAME credential reads,
/// so a destination's publish and delete can never disagree about which
/// credential it needs. Instagram again always builds (a configured-but-
/// refusing adapter), because its honest answer is `Unsupported`, not a
/// missing credential.
#[must_use]
pub fn build_live_deleter(
    view: &xpst_surface::config_view::ConfigView,
    config_dir: &Path,
    platform: &str,
) -> Option<Box<dyn crate::delete::LiveDeleter>> {
    let store = xpst_auth::credentials::CredentialStore::new(config_dir);
    match platform {
        "bluesky" => {
            let service = view.python_text("bluesky", "service");
            let identifier = {
                let from_store = store.retrieve("bluesky_identifier").unwrap_or_default();
                if from_store.trim().is_empty() {
                    view.python_text("bluesky", "identifier")
                } else {
                    from_store
                }
            };
            let app_password = store.retrieve("bluesky_app_password").unwrap_or_default();
            crate::bluesky::live_publisher_persistent(
                &service,
                &identifier,
                &app_password,
                config_dir,
            )
            .ok()
            .map(|publisher| Box::new(publisher) as Box<dyn crate::delete::LiveDeleter>)
        }
        "youtube" => {
            let document = youtube_token_document(view, &store)?;
            crate::youtube::live_deleter(&document).ok()
        }
        "x" => {
            let credentials = xpst_provider_x::Credentials::new(
                view.python_text("x", "api_key"),
                view.python_text("x", "api_secret"),
                view.python_text("x", "access_token"),
                view.python_text("x", "access_token_secret"),
            );
            let account = view.python_text("x", "username");
            let account = if account.trim().is_empty() {
                "default".to_owned()
            } else {
                account
            };
            crate::x::live_publisher(credentials, &account)
                .ok()
                .map(|publisher| Box::new(publisher) as Box<dyn crate::delete::LiveDeleter>)
        }
        "instagram" => {
            let user_id = instagram_user_id(view);
            let token = instagram_access_token(&store);
            Some(Box::new(crate::instagram::live_publisher(&user_id, &token))
                as Box<dyn crate::delete::LiveDeleter>)
        }
        _ => None,
    }
}

/// The Instagram professional account id.
///
/// `accounts.instagram.user_id` is the canonical key; `graph_ig_user_id` and
/// `business_account_id` are the spellings the shipped engine's setup wizard
/// writes, so all three are read. The retired `instagram_session.json` is
/// deliberately never consulted: it belongs to the cookie-session path, which
/// cannot publish through the Graph API at all.
#[must_use]
pub fn instagram_user_id(view: &xpst_surface::config_view::ConfigView) -> String {
    for key in ["user_id", "graph_ig_user_id", "business_account_id"] {
        let value = view.python_text("instagram", key);
        if !value.trim().is_empty() {
            return value.trim().to_owned();
        }
    }
    String::new()
}

/// The Instagram Graph access token.
///
/// `instagram_graph_token` is what `xpst auth instagram` stores;
/// `instagram_access_token` is the older key. Both are read from the encrypted
/// store, never from `config.yaml` — a token in a plaintext config is a token in
/// every backup.
#[must_use]
pub fn instagram_access_token(store: &xpst_auth::credentials::CredentialStore) -> String {
    for key in ["instagram_graph_token", "instagram_access_token"] {
        if let Some(value) = store.retrieve(key) {
            if !value.trim().is_empty() {
                return value.trim().to_owned();
            }
        }
    }
    String::new()
}

/// The `google.oauth2.credentials` document the credential store holds.
///
/// `connect` writes `youtube_token` (the JSON) into the encrypted store and
/// `youtube_token.json` beside it; the document's `token` is the bearer and its
/// `refresh_token`/`client_id`/`client_secret` are what a refresh needs. An
/// absent or unreadable document is `None`, which the factory reports as
/// `YOUTUBE_UPLOAD_ERROR: YouTube credentials expired or missing. …`.
#[must_use]
pub fn youtube_token_document(
    view: &xpst_surface::config_view::ConfigView,
    store: &xpst_auth::credentials::CredentialStore,
) -> Option<serde_json::Value> {
    store.retrieve_json("youtube_token").or_else(|| {
        let path = view.python_text("youtube", "token_file");
        let path = if path.trim().is_empty() {
            "~/.xpst/credentials/youtube_token.json".to_owned()
        } else {
            path
        };
        let path = xpst_config::expand_home(&path);
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
    })
}

/// The sentence the shipped uploader raises when it has no credential, per
/// platform.
///
/// Each is the uploader's own `ValueError`/`UploadResult` text, which the upload
/// service turns into a failed row and the run exits the auth family. Reproduced
/// verbatim so the document matches — a different sentence here would be a
/// different document for the same fact.
///
/// **YouTube has three, not one.** `SessionManager.get_youtube_service` — the
/// path the engine actually takes, because `CrossPostEngine.__init__` hands
/// every uploader its `session_manager` — distinguishes:
///
/// * no stored token and no token file → `YouTube is not configured yet (no
///   stored OAuth token).` (the stranger-install fix: a fresh install must not
///   be told its credentials expired when none ever existed);
/// * a token document that will not load, or one that expired and could not be
///   refreshed → `YouTube credentials expired or invalid.`;
/// * `_get_service_direct` (the no-session-manager fallback) → `YouTube
///   credentials expired or missing.`
///
/// `store` is what decides between them, so the sentence is a fact about the
/// profile rather than a constant. Tranche 6 shipped only the third and its
/// capture patched `_get_service` to raise it, which is why the difference was
/// invisible until a real profile was driven.
///
/// **X has two, and the ROUTE decides which.** The shipped uploader has two
/// separate failure mappers for the same missing cookie jar:
///
/// * the media path (`_upload_twikit`'s generic `except`) →
///   `X_UPLOAD_ERROR: X cookies not found. Run: xpst auth x`;
/// * the text path (`_text_failure`'s generic fallback) →
///   `X_POST_TEXT_ERROR: X cookies not found. Run: xpst auth x`.
///
/// A `schedule run` entry with `content_type: "text"` fires through
/// `engine.post_text` → `upload_text_to_platform` → `uploader.post_text`, so it
/// reports the SECOND sentence. Reporting the media one for it was a different
/// document for the same fact, and no row could see it because the only live
/// `schedule run` row fired a video entry.
#[must_use]
pub fn credential_message(
    platform: &str,
    view: &xpst_surface::config_view::ConfigView,
    store: &xpst_auth::credentials::CredentialStore,
) -> Option<String> {
    credential_message_for(platform, view, store, "video")
}

/// [`credential_message`] for a caller that knows the route the attempt takes.
///
/// `route` is the content verdict's route (`text`, `video`, `image`,
/// `carousel`). Only X's sentence depends on it today; every other provider
/// raises the same text on both paths.
#[must_use]
pub fn credential_message_for(
    platform: &str,
    view: &xpst_surface::config_view::ConfigView,
    store: &xpst_auth::credentials::CredentialStore,
    route: &str,
) -> Option<String> {
    match platform {
        "bluesky" => Some(NOT_CONFIGURED.to_owned()),
        "youtube" => Some(crate::youtube::credential_message(
            youtube_token_document(view, store).as_ref(),
            &youtube_token_path(view),
        )),
        // The shipped `XUploader.post_text` dispatches on `auth_mode`: the
        // cookie path (`twikit`) raises `X cookies not found. Run: xpst auth x`
        // when no jar is stored, and only the `api_v2` path raises
        // `X_API_V2_NOT_CONFIGURED`. Reporting the api_v2 sentence for a
        // cookie-mode account is a different document for the same fact.
        "x" => {
            let mode = view.python_text("x", "auth_mode");
            let mode = if mode.trim().is_empty() {
                "cookies".to_owned()
            } else {
                mode.trim().to_ascii_lowercase()
            };
            if mode == "api_v2" {
                Some(crate::x::NOT_CONFIGURED.to_owned())
            } else if route == crate::defer::TEXT_ROUTE {
                Some(crate::x::COOKIES_NOT_FOUND_TEXT.to_owned())
            } else {
                Some(crate::x::COOKIES_NOT_FOUND.to_owned())
            }
        }
        _ => None,
    }
}

/// The token file the shipped `accounts.youtube.token_file` names.
///
/// `_fix_legacy_paths` rewrites a `~/.xpst/` prefix to the config directory, and
/// the default is `~/.xpst/credentials/youtube_token.json`; an empty field means
/// the default, exactly as `youtube_token_document` reads it.
#[must_use]
pub fn youtube_token_path(view: &xpst_surface::config_view::ConfigView) -> String {
    let path = view.python_text("youtube", "token_file");
    let path = if path.trim().is_empty() {
        "~/.xpst/credentials/youtube_token.json".to_owned()
    } else {
        path
    };
    xpst_config::expand_home(&path)
}

/// The message the shipped uploader raises when it has no credential.
///
/// `BlueskyUploader._create_session` raises `ValueError` with this sentence, the
/// upload service turns it into a failed `UploadResult`, and the run reports one
/// failed row and exits 3. Reproduced verbatim so the document matches.
pub const NOT_CONFIGURED: &str = "BLUESKY_NOT_CONFIGURED: no Bluesky handle/app password is \
                                  stored. Run `xpst auth bluesky` (Settings on the desktop app) \
                                  to connect the account.";

/// The copy each attempted destination received, for the payload.
///
/// The shipped engine records `result.captions[platform]` for every destination
/// it ATTEMPTED — before the uploader runs, so a destination whose uploader then
/// failed still carries the copy it was handed — and leaves the map empty for a
/// text post, whose route never fills it. A destination the plan decided against
/// is not attempted and is not in the map.
#[must_use]
pub fn attempted_captions(
    confirmed: &ConfirmedPlan,
    report: &PlanReport,
    content_type: &str,
) -> BTreeMap<String, String> {
    if content_type == "text" {
        return BTreeMap::new();
    }
    let attempted: Vec<&str> = report
        .entries()
        .iter()
        .filter(|entry| entry.attempted_this_run)
        .map(|entry| entry.platform.as_str())
        .collect();
    confirmed
        .destinations()
        .iter()
        .filter(|record| attempted.contains(&record.platform()))
        .filter_map(|record| {
            record
                .intent()
                .map(|intent| (record.platform().to_owned(), intent.caption.clone()))
        })
        .collect()
}

/// The per-destination states for a run whose adapters could not be built.
///
/// One row per destination that had an intent, carrying **that destination's**
/// own sentence — never another platform's.
fn credential_failure_states(
    confirmed: &ConfirmedPlan,
    failures: &BTreeMap<String, String>,
) -> Vec<Value> {
    confirmed
        .destinations()
        .iter()
        .filter(|record| record.intent().is_some())
        .map(|record| {
            // A destination the shipped engine already recorded as posted was
            // settled before the adapters were built: it is not a failure row,
            // it is the `already_posted` no-op the engine reports as published.
            if matches!(
                record.outcome(),
                Some(DestinationOutcome::SkippedDuplicate(_))
            ) {
                return json!({
                    "platform": record.platform(),
                    "state": "posted",
                    "reason": Value::Null,
                    "is_failure": false,
                    "resume_after": Value::Null,
                    "connect_command": Value::Null,
                });
            }
            let message = failures.get(record.platform()).cloned().unwrap_or_default();
            json!({
                "platform": record.platform(),
                "state": "failed",
                "reason": message,
                "is_failure": true,
                "resume_after": Value::Null,
                "connect_command": Value::Null,
            })
        })
        .collect()
}
