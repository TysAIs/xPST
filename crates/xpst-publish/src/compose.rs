//! The composition: one request → the ported decisions → the pipeline's
//! `plan`/`confirm`.
//!
//! This module owns no decision of its own. It calls, in the order the shipped
//! engine calls them:
//!
//! 1. `detect_content_type` and `resolve_targets` (`xpst-core::preflight`) —
//!    the destination set, with no implied "all";
//! 2. `ContentRequest` + `content_verdict` (`xpst-surface::content_request`) —
//!    the ONE content answer every surface reports;
//! 3. `build_route_plan` (`xpst-core::preflight` over
//!    `xpst-surface::preflight::Host`) — the per-destination route, envelope,
//!    constraints, blockers, warnings and visibility;
//! 4. `plan_post` (`xpst-core::preflight`) — the per-destination ingest verdict
//!    the CLI's dry run merges into its blockers;
//! 5. `xpst_pipeline::Pipeline::plan` and `::confirm` — the pipeline's own
//!    route plan and frozen per-destination intents.
//!
//! Step 5 is what makes this the composition root rather than a payload
//! builder: the dry run proves the pipeline can freeze the request, and the
//! frozen plan is what a later tranche hands to an adapter. Nothing here calls
//! `publish`, and no `DestinationPublisher` is registered, so a publish attempt
//! would answer `NoPublisher` instead of reaching a platform.

use std::path::Path;

use xpst_core::ingest::DestinationCapability;
use xpst_core::plan::{self as route_plan, MediaMeasurement, RouteRequest};
use xpst_core::preflight::{self, PlanRequest, PostPlanResult, PreflightHost, RoutePlan};
use xpst_limits::{Decision, LimitsStore, Platform, Request as LimitsRequest};
use xpst_pipeline::gate::{GateDecision, GateRequest, LimitsGate};
use xpst_pipeline::intent::{ConfirmError, ConfirmedPlan, PublicationContent};
use xpst_pipeline::provider::PublisherSet;
use xpst_pipeline::Pipeline;
use xpst_surface::content_request::{self, ContentIssue, ContentRequest, DestinationOverride};
use xpst_surface::preflight::Host;

use crate::request::PostRequest;

/// The content blockers that refuse a post *before* any uploader runs.
///
/// `_pre_upload_refusal_blockers`: every content-type/capability finding is one
/// of them, EXCEPT a media-transport refusal (`THREADS_NEEDS_URL`), which the
/// publishing pipeline reports per destination. Gating it here too would
/// pre-empt that report with one envelope and change the documented exit code.
#[must_use]
pub fn pre_upload_refusal_blockers(request: &ContentRequest) -> Vec<ContentIssue> {
    let mut blockers: Vec<ContentIssue> = Vec::new();
    for issue in content_request::blocking_issues(request) {
        let platform = issue
            .platform
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        // The transport blocker is keyed on the media path, not the caption, so
        // ask it about each media item the way `validate_content_request` does.
        let transport_code = if platform.is_empty() {
            None
        } else {
            request
                .media
                .iter()
                .find_map(|item| xpst_core::preflight::media_transport_blocker(&platform, item))
                .map(|(code, _)| code)
        };
        if transport_code.is_some_and(|code| code == issue.code) {
            continue;
        }
        blockers.push(issue);
    }
    blockers
}

/// The visibility advisories: which destinations publish publicly anyway.
///
/// `_visibility_advisories`: empty for the default (nothing requested). A
/// destination whose *route* cannot honour the request at all is a refusal, not
/// an advisory, and arrives as a plan blocker instead.
#[must_use]
pub fn visibility_advisories(
    targets: &[String],
    visibility: Option<&str>,
    tiktok: Option<&xpst_core::visibility::TiktokRoute>,
) -> Vec<String> {
    let Some(requested) = xpst_core::visibility::normalize(visibility) else {
        return Vec::new();
    };
    let mut ignored: Vec<String> = Vec::new();
    let mut honouring: Vec<String> = Vec::new();
    for platform in targets {
        let name = platform.trim().to_lowercase();
        if name.is_empty() {
            continue;
        }
        let route = xpst_core::visibility::publish_route(tiktok, &name, Some(&requested));
        if xpst_core::visibility::advisory(&name, Some(&requested), route).is_some() {
            ignored.push(name);
        } else if xpst_core::visibility::refusal(&name, Some(&requested), route).is_none() {
            honouring.push(name);
        }
    }
    if ignored.is_empty() {
        return Vec::new();
    }
    let honoured_text = if honouring.is_empty() {
        "No destination in this request honours the flag.".to_owned()
    } else {
        format!("Only {} honours the flag.", honouring.join(", "))
    };
    let those = if ignored.len() > 1 {
        "those destinations"
    } else {
        "that destination"
    };
    vec![format!(
        "{ignored} cannot honour --visibility {requested}: there is no per-post {requested} mode \
         there, so this post is PUBLIC on {those}. {honoured_text}",
        ignored = ignored.join(", "),
    )]
}

/// The pipeline's limits gate, in its **dry-run** form.
///
/// The real gate ([`xpst_pipeline::EnvelopeGate`]) records a publish slot when it
/// answers ALLOW — a write a dry run must not make. This one asks the same
/// ledger the same question through [`LimitsStore::decide`], which is documented
/// as the advisory path, and never claims. A test pins that the ledger file is
/// byte-identical before and after a dry run.
pub struct DryRunGate<'a> {
    store: &'a LimitsStore,
    now_ms: i64,
    /// The last decision, so the report can name the rule that would have
    /// deferred or refused.
    last: Option<Decision>,
}

impl<'a> DryRunGate<'a> {
    #[must_use]
    pub fn new(store: &'a LimitsStore, now_ms: i64) -> Self {
        Self {
            store,
            now_ms,
            last: None,
        }
    }

    /// The decision the gate last answered, for the report.
    #[must_use]
    pub fn last_decision(&self) -> Option<&Decision> {
        self.last.as_ref()
    }
}

impl LimitsGate for DryRunGate<'_> {
    fn check(&mut self, request: &GateRequest<'_>) -> GateDecision {
        let Some(platform) = Platform::parse(request.platform) else {
            return GateDecision::refuse(
                "UNKNOWN_PLATFORM",
                format!(
                    "{} has no rate envelope, so xPST cannot pace a publish to it; refusing \
                     rather than posting unmeasured",
                    request.platform
                ),
            );
        };
        let limits_request = LimitsRequest {
            platform,
            account: request.account,
            now_ms: self.now_ms,
            asset: request.asset,
        };
        let decision = self.store.decide(&limits_request);
        self.last = Some(decision.clone());
        match decision {
            Decision::Allow { .. } => GateDecision::Allow,
            Decision::Defer { until_ms, rule, .. } => GateDecision::Defer {
                until_ms,
                detail: format!(
                    "{rule}: {} is inside its minimum interval; the next slot is at {until_ms} ms",
                    request.platform
                ),
            },
            Decision::Refuse {
                code,
                rule,
                retry_after_ms,
                detail,
            } => GateDecision::Refuse {
                code: code.as_str().to_owned(),
                detail: format!("{rule}: {detail}"),
                retry_after_ms,
            },
        }
    }
}

/// What the pipeline's `confirm` froze, summarised for the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedSummary {
    pub plan_id: String,
    /// Destinations with a frozen intent (they would be published to).
    pub intents: Vec<String>,
    /// Destinations the plan refused, with the refusal code.
    pub refused: Vec<(String, String)>,
}

/// Everything the dry run computed, before either surface renders it.
#[derive(Clone)]
pub struct Composition {
    /// `detect_content_type(media, content_type)`.
    pub detected_content_type: String,
    /// `resolve_targets(...)`: the destination set and where it came from.
    pub resolution: preflight::TargetResolution,
    /// The one content answer.
    pub content_request: ContentRequest,
    pub content_verdict: serde_json::Value,
    /// `_pre_upload_refusal_blockers`.
    pub refusal_blockers: Vec<ContentIssue>,
    /// `build_route_plan(...)`.
    pub route_plan: RoutePlan,
    /// `PostPreflightService.plan(...)`, or the sentence explaining why it could
    /// not run.
    pub plan: Result<PostPlanResult, String>,
    /// `_visibility_advisories`.
    pub visibility_advisories: Vec<String>,
    /// The pipeline's own route plan (`Pipeline::plan`).
    pub pipeline_plan: route_plan::RoutePlan,
    /// The frozen plan (`Pipeline::confirm`), or the reason it refused.
    pub confirmed: Result<ConfirmedSummary, ConfirmError>,
    /// The limits decision per destination, from the dry-run gate.
    pub gate: Vec<(String, GateDecision)>,
    /// Blocks the shipped engine can produce that this engine cannot, each with
    /// the reason it cannot.
    ///
    /// The dry-run contract requires that a block the Rust engine cannot
    /// reproduce is reported `unavailable` with a named reason — never invented
    /// and never silently dropped. Today the list is empty on every reachable
    /// path (the loudness check IS ported, `xpst-media::loudness`, so the one
    /// candidate is covered), and it is carried as a field rather than a comment
    /// so a future gap has somewhere honest to land. A test pins that it is
    /// empty for a media request, which is the row that would notice.
    pub unavailable: Vec<Unavailable>,
}

/// One block the Rust engine cannot produce, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    /// The shipped engine's block code (`MEDIA_SPEC_LOUDNESS`, …).
    pub code: String,
    /// The destination it would have been reported for.
    pub platform: String,
    /// Why this engine cannot produce it.
    pub reason: String,
}

impl Unavailable {
    /// The report line: `unavailable: <code> on <platform> — <reason>`.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "unavailable: {} on {} — {}",
            self.code, self.platform, self.reason
        )
    }
}

impl Composition {
    /// The composition a batch candidate carries when the posting window is
    /// closed: no content verdict, no plan, and the destination set the caller
    /// resolved.
    ///
    /// The shipped engine's `_process_video` never reaches the plan in that
    /// case — `upload_to_platform` answers the anti-bot gate first — so the
    /// document a batch command serves is the engine's `CrossPostResult`, not a
    /// composition. This value exists so the outcome can still carry the
    /// destination set (the batch rule reads the rows, not the plan).
    #[must_use]
    pub fn window_refusal(targets: &[String]) -> Self {
        Self::window_refusal_for(targets, "video")
    }

    /// [`Self::window_refusal`] for a batch candidate publishing `content_type`.
    ///
    /// The route is the entry's own (`post_text` asks `_content_refusal` about
    /// `"text"`), so the document a refused fire renders names the format the
    /// entry actually carries — a text entry to a video-only destination is a
    /// TEXT refusal, not a video one.
    pub fn window_refusal_for(targets: &[String], content_type: &str) -> Self {
        Self {
            detected_content_type: content_type.to_owned(),
            resolution: preflight::TargetResolution {
                targets: targets.to_vec(),
                source: "explicit".to_owned(),
                content_type: Some(content_type.to_owned()),
                errors: Vec::new(),
            },
            content_request: ContentRequest {
                content_type: None,
                media: Vec::new(),
                text: String::new(),
                platforms: targets.to_vec(),
                overrides: std::collections::BTreeMap::new(),
                raw_content_type: None,
            },
            content_verdict: serde_json::json!({}),
            refusal_blockers: Vec::new(),
            route_plan: RoutePlan {
                content_type: Some(content_type.to_owned()),
                source: "explicit".to_owned(),
                destinations: Vec::new(),
                errors: Vec::new(),
                request_blockers: Vec::new(),
            },
            plan: Ok(PostPlanResult {
                platforms: Vec::new(),
                request_blockers: Vec::new(),
            }),
            visibility_advisories: Vec::new(),
            pipeline_plan: route_plan::RoutePlan {
                content_type: None,
                accepted: Vec::new(),
                destinations: Vec::new(),
                request_blockers: Vec::new(),
            },
            confirmed: Ok(ConfirmedSummary {
                plan_id: "window".to_owned(),
                intents: Vec::new(),
                refused: Vec::new(),
            }),
            gate: Vec::new(),
            unavailable: Vec::new(),
        }
    }

    /// The merged blocker list the CLI's dry run reports.
    ///
    /// `verdict["blockers"]` first, then every plan hard blocker whose message
    /// the verdict did not already carry — the CLI's own de-duplication.
    #[must_use]
    pub fn merged_blockers(&self) -> Vec<String> {
        let mut merged: Vec<String> = self
            .content_verdict
            .get("blockers")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let seen: Vec<String> = merged.clone();
        match &self.plan {
            Ok(plan) => {
                for issue in plan.hard_blockers() {
                    if !seen.contains(&issue.message) {
                        merged.push(issue.message.clone());
                    }
                }
            }
            Err(detail) => merged.push(detail.clone()),
        }
        merged
    }

    /// `ready`: the plan is ready, nothing blocks, and something would publish.
    ///
    /// One invariant, kept by the HTTP preflight and the MCP dry run: a payload
    /// may not call a request publishable while it lists a hard blocker.
    #[must_use]
    pub fn ready(&self) -> bool {
        let plan_ready = self.plan.as_ref().is_ok_and(PostPlanResult::ready);
        plan_ready
            && self.merged_blockers().is_empty()
            && !self.route_plan.posting_destinations().is_empty()
    }

    /// The visibility refusals the route plan recorded (`refused_visibility`).
    #[must_use]
    pub fn visibility_refusals(&self) -> Vec<String> {
        self.route_plan
            .destinations
            .iter()
            .filter(|item| item.state == xpst_core::visibility::REFUSED_VISIBILITY_STATE)
            .map(|item| item.reason.clone())
            .collect()
    }

    /// `would publish: N of M`, with the reason for every miss.
    ///
    /// `M` is the resolved destination set; `N` is the destinations the route
    /// plan says will publish. Zero is a legitimate and honest result.
    #[must_use]
    pub fn would_publish(&self) -> (usize, usize) {
        (
            self.route_plan.posting_destinations().len(),
            self.route_plan.destinations.len(),
        )
    }
}

/// The two knobs the two surfaces set differently on `PostPlanRequest`.
///
/// Python's `PostPlanRequest` defaults both on, and the two dry runs disagree:
///
/// * the CLI passes `include_transform=False` (it never prints a transform plan
///   and the probe cost is not free) and leaves `check_loudness` at its default
///   `True`;
/// * the MCP tool passes neither, so it gets the transform plans AND the
///   loudness pass — which is why its `plan` carries a `loudness` check and a
///   `MEDIA_SPEC_LOUDNESS` warning the CLI's does not.
///
/// Reproducing that difference is the point: a shared default would make one
/// surface's document wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanShape {
    pub include_transform: bool,
    pub check_loudness: bool,
}

impl PlanShape {
    /// The CLI's `post --dry-run`: no transform plans, loudness on.
    pub const CLI: Self = Self {
        include_transform: false,
        check_loudness: true,
    };

    /// The MCP tool's `xpst_post` dry run: `PostPlanRequest`'s own defaults.
    pub const MCP: Self = Self {
        include_transform: true,
        check_loudness: true,
    };
}

/// Compose one request into every ported decision, then freeze it.
///
/// `now_ms` is the caller's clock (the limits ledger and the pipeline both take
/// one); `account` is the account the publish would be charged to, which the
/// shipped engine derives from the platform's configured handle.
pub fn compose(
    host: &Host<'_>,
    request: &PostRequest,
    now_ms: i64,
    account: &dyn Fn(&str) -> String,
    limits: &LimitsStore,
    shape: PlanShape,
) -> Composition {
    let detected_content_type =
        preflight::detect_content_type(&request.media_paths, request.content_type.as_deref());
    let connected = preflight::connected_destinations(host);
    let resolution = preflight::resolve_targets(
        &connected,
        request.platforms.as_deref(),
        request.all_connected,
        Some(&detected_content_type),
    );
    let targets = resolution.targets.clone();

    let content_request = build_content_request(request, &targets);
    let content_verdict = content_request::content_verdict(&content_request);
    let refusal_blockers = pre_upload_refusal_blockers(&content_request);

    let per_platform_captions: Vec<(String, String)> = request
        .caption_for
        .iter()
        .filter_map(|(name, over)| over.text.clone().map(|text| (name.clone(), text)))
        .collect();

    let route_request = PlanRequest {
        media_paths: request.media_paths.clone(),
        caption: request.body.clone(),
        per_platform_captions: per_platform_captions.clone(),
        content_type: Some(detected_content_type.clone()),
        // The user's own request, not the resolved list: the plan must keep
        // reporting whether this set was explicit, `--all`, or the format route.
        requested: request.platforms.clone(),
        all_connected: request.all_connected,
        include_transform: false,
        include_readiness: true,
        probe_media: true,
        visibility: request.visibility.clone(),
        check_loudness: false,
    };
    let route_plan = preflight::build_route_plan(host, &route_request);

    // The CLI's dry run asks the canonical planner the same question the live
    // run would face, with the transform plans skipped (this surface never
    // prints them and the probe cost is not free).
    let plan_request = PlanRequest {
        media_paths: request.media_paths.clone(),
        caption: request.body.clone(),
        per_platform_captions,
        // Only a type the request actually states counts: a plan may not infer a
        // media-less type from a missing media list.
        content_type: content_request
            .is_explicit_content_type()
            .then(|| content_request.effective_content_type().as_str().to_owned()),
        requested: Some(targets.clone()),
        all_connected: false,
        include_transform: shape.include_transform,
        include_readiness: true,
        probe_media: true,
        visibility: request.visibility.clone(),
        check_loudness: shape.check_loudness,
    };
    let plan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        preflight::plan_post(host, &plan_request, &targets)
    }))
    .map_err(|_| "Preflight could not run: the planner panicked".to_owned());

    let visibility_advisories = visibility_advisories(
        &targets,
        request.visibility.as_deref(),
        host.tiktok_route().as_ref(),
    );

    // ── The pipeline's own plan and confirm ────────────────────────────────
    let measurements: Vec<MediaMeasurement> = request
        .media_paths
        .iter()
        .map(|path| measure(path))
        .collect();
    let mut pipeline_request = RouteRequest::new(measurements, request.body.clone());
    if let Some(content_type) = request.content_type.clone() {
        pipeline_request = pipeline_request.with_content_type(content_type);
    }
    let capabilities: Vec<DestinationCapability> = targets
        .iter()
        .map(|platform| {
            let enabled = host.enabled(platform);
            let auth = host.auth(platform);
            DestinationCapability::built_in(platform, enabled, auth.ready)
                .unwrap_or_else(|| DestinationCapability::undeclared(platform, enabled, auth.ready))
                .with_auth_detail(auth.detail)
        })
        .collect();

    let mut gate = DryRunGate::new(limits, now_ms);
    let publishers = PublisherSet::new();
    let pipeline = Pipeline::new(&mut gate, publishers);
    let pipeline_plan = pipeline.plan(&pipeline_request, &capabilities);

    let content_hash = content_identity(request);
    let mut publication = PublicationContent::new(content_hash.clone(), request.body.clone())
        .with_media(
            request
                .media_paths
                .iter()
                .map(|path| xpst_pipeline::intent::MediaRef::new(path.clone(), String::new()))
                .collect(),
        );
    for (platform, over) in &request.caption_for {
        if let Some(text) = &over.text {
            publication = publication.with_caption_for(platform.clone(), text.clone());
        }
    }
    let confirmed = pipeline
        .confirm(&pipeline_plan, &publication)
        .map(|frozen: ConfirmedPlan| ConfirmedSummary {
            plan_id: frozen.plan_id().to_owned(),
            intents: frozen
                .destinations()
                .iter()
                .filter(|record| record.intent().is_some())
                .map(|record| record.platform().to_owned())
                .collect(),
            refused: frozen
                .destinations()
                .iter()
                .filter(|record| record.intent().is_none())
                .map(|record| {
                    let code = record
                        .outcome()
                        .map(|outcome| outcome.as_str().to_owned())
                        .unwrap_or_else(|| "refused".to_owned());
                    (record.platform().to_owned(), code)
                })
                .collect(),
        });

    // The gate is consulted for every destination the plan would publish to, so
    // the report can name a cooldown or a daily cap the live run would hit. It
    // is the advisory path: nothing is claimed.
    let mut gate_rows: Vec<(String, GateDecision)> = Vec::new();
    for platform in pipeline_plan.accepted.iter() {
        let charged = account(platform);
        let decision = gate.check(&GateRequest {
            platform,
            account: &charged,
            now_ms,
            asset: Some(&content_hash),
        });
        gate_rows.push((platform.clone(), decision));
    }

    Composition {
        detected_content_type,
        resolution,
        content_request,
        content_verdict,
        refusal_blockers,
        route_plan,
        plan,
        visibility_advisories,
        pipeline_plan,
        confirmed,
        gate: gate_rows,
        // Every block the shipped engine can produce on this path is ported
        // (`xpst-media::loudness` covers the one that shells out), so nothing is
        // reported unavailable. A future gap appends here with its reason.
        unavailable: Vec::new(),
    }
}

/// `ContentRequest.from_legacy(media, body, targets, content_type, overrides)`.
///
/// The overrides are carried on the request because the copy that is *validated*
/// has to be the copy that is *sent*: without it a valid short X caption is
/// refused for the shared YouTube-length body.
fn build_content_request(request: &PostRequest, targets: &[String]) -> ContentRequest {
    let mut overrides = std::collections::BTreeMap::new();
    for (name, over) in &request.caption_for {
        if over.text.is_some() || over.content_type.is_some() {
            overrides.insert(name.clone(), over.clone());
        }
    }
    let content_type = request
        .content_type
        .as_deref()
        .and_then(|raw| xpst_core::content::coerce_content_type(raw).ok());
    ContentRequest {
        content_type,
        media: request
            .media_paths
            .iter()
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .take(xpst_core::content::MAX_MEDIA_ITEMS)
            .collect(),
        text: request.body.clone(),
        platforms: targets
            .iter()
            .map(|item| item.trim().to_lowercase())
            .filter(|item| !item.is_empty())
            .collect(),
        overrides,
        raw_content_type: request.content_type.clone(),
    }
}

/// The content identity the pipeline's idempotency key is derived from.
///
/// The shipped engine hashes the bytes; a dry run must not read a large file
/// twice, so this hashes the request's own identity (the media paths, the body
/// and the per-destination copy). It is stable for the same request, which is
/// all `confirm` needs — the real content hash arrives with the adapters in
/// tranche 5.
fn content_identity(request: &PostRequest) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for path in &request.media_paths {
        hasher.update(path.as_bytes());
        hasher.update([0u8]);
    }
    hasher.update(request.body.as_bytes());
    hasher.update([0u8]);
    for (platform, over) in &request.caption_for {
        hasher.update(platform.as_bytes());
        hasher.update([0u8]);
        if let Some(text) = &over.text {
            hasher.update(text.as_bytes());
        }
        hasher.update([0u8]);
    }
    format!("{:x}", hasher.finalize())
}

/// A `MediaMeasurement` from the file's metadata, without probing it.
///
/// The pipeline's route plan judges containers, sizes and caption lengths; the
/// duration, dimensions and codec come from the preflight's own ffprobe pass,
/// which is the one that was byte-compared (the harness was removed in M0.2).
/// `None` means "not measured", never zero.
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

/// The overrides a `--caption-for` produced, for a caller that needs the map.
#[must_use]
pub fn caption_overrides(
    request: &PostRequest,
) -> std::collections::BTreeMap<String, DestinationOverride> {
    request.caption_for.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_visibility_advisory_names_the_destinations_that_publish_publicly() {
        let targets = vec!["x".to_owned(), "youtube".to_owned()];
        let notes = visibility_advisories(&targets, Some("private"), None);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("x cannot honour --visibility private"));
        assert!(notes[0].contains("Only youtube honours the flag."));
    }

    #[test]
    fn nothing_requested_means_no_advisory() {
        let targets = vec!["x".to_owned()];
        assert!(visibility_advisories(&targets, None, None).is_empty());
        assert!(visibility_advisories(&targets, Some(""), None).is_empty());
    }

    #[test]
    fn a_destination_that_honours_the_request_is_not_named() {
        let targets = vec!["youtube".to_owned()];
        assert!(visibility_advisories(&targets, Some("private"), None).is_empty());
    }
}
