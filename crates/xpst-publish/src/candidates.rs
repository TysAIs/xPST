//! The batch commands' publish half: one candidate → one live publish.
//!
//! `run`, `watch`, `schedule run`, `backfill` and `failures retry` all do the
//! same three things per candidate — download the media, compose a
//! [`PostRequest`] that records under the SOURCE's own `video_id`, and call the
//! composition root — and the two surfaces (the CLI command and the MCP tool)
//! must do them identically. The helper therefore lives here, below both
//! surfaces, next to the composition root it drives.
//!
//! **Why the download is here and not in the caller.** A yt-dlp source lists
//! metadata only (`media_paths` is empty until something fetches the file), so a
//! batch command that published `video.url` would hand the composition root an
//! `https://…` string and every destination would refuse it with
//! `REMOTE_MEDIA_UNSUPPORTED`. The shipped engine downloads first
//! (`CrossPostEngine._process_video` → `source.download`), and a download that
//! fails is a per-candidate failure — reported, never silently skipped.
//!
//! **Why the record id is the source's.** `filter_new` asks `state.json` whether
//! `posted_videos[<video_id>]` has a destination, and the shipped engine writes
//! that record under the source's own id. A publish that keyed on
//! `<stem>-<hash>` instead would leave the next cycle's question unanswered and
//! re-publish the same video forever.

use std::path::Path;

use serde_json::Value;

use xpst_source::service::{SourceService, VideoMetadata};
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

use crate::compose::PlanShape;
use crate::live::{publish_live_with, LiveContext, LiveOutcome};
use crate::request::PostRequest;

/// Everything a batch publish needs from its caller, in one value.
///
/// A struct rather than eleven positional parameters: the last four are all
/// optional knobs (`runtime`, `owner`, `shape`, `downloads`) and a positional
/// call site reads `None, "x", CLI, path` with no clue which is which.
pub struct BatchContext<'a> {
    /// The caller's runtime, or `None` to build a fresh one per publish.
    ///
    /// A CLI command builds one and drives every candidate on it; the MCP tool
    /// passes `None` because its handler already runs inside a runtime.
    pub runtime: Option<&'a tokio::runtime::Runtime>,
    /// The config view the adapter factory reads.
    pub view: &'a ConfigView,
    /// The config directory (state, credentials, the posting window).
    pub config_dir: &'a Path,
    /// The environment the composition root reads (`XPST_NOW_MS`, …).
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The preflight host (config, credentials, quotas, the probe).
    pub host: &'a Host<'a>,
    /// Who owns the attempts this run makes.
    pub owner: &'a str,
    /// The surface's plan shape (`CLI` or `MCP`).
    pub shape: PlanShape,
    /// The adapter factory this run publishes through, or `None` for the live
    /// one ([`crate::live::build_live_adapter`]).
    ///
    /// The batch surfaces build the SAME factory the manual ones do — a missing
    /// credential is still the uploader's own per-destination failure — and
    /// `None` is that factory. A test injects its own so a batch publish can be
    /// driven end to end with no credential, no socket and no real account:
    /// without this seam the only way to exercise `xpst_run`/`xpst_backfill`/
    /// `xpst_failures_retry` was to seed a credential and hope the provider
    /// failed before it dialled out.
    pub adapters: Option<&'a AdapterFactory<'a>>,
}

/// The adapter factory a batch publish publishes through.
///
/// One alias, because the trait-object spelling is long enough that a second
/// hand-written copy drifts.
pub type AdapterFactory<'a> =
    dyn Fn(&str) -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> + 'a;

/// The adapter factory a batch publish uses when the caller injects none.
///
/// [`crate::live::build_live_adapter`] — the ONE place both live surfaces read a
/// credential, so the CLI and the MCP tools cannot drift apart about which
/// credential a destination needs (or about refreshing YouTube's token).
pub fn live_adapters<'a>(
    view: &'a ConfigView,
    config_dir: &'a Path,
) -> impl Fn(&str) -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> + 'a {
    move |platform: &str| crate::live::build_live_adapter(view, config_dir, platform)
}

/// What one candidate's publish did.
pub struct CandidateRun {
    /// The source's own `video_id` (the `state.json` key).
    pub video_id: String,
    /// The caption the candidate carried.
    pub caption: String,
    /// The local file that was published, when the download succeeded.
    pub media_path: Option<String>,
    /// The download failure, when the source could not produce the file.
    pub download_error: Option<String>,
    /// The publish outcome, when the download succeeded.
    pub outcome: Option<LiveOutcome>,
}

impl CandidateRun {
    /// True when the candidate never reached a provider.
    #[must_use]
    pub fn download_failed(&self) -> bool {
        self.download_error.is_some()
    }
}

/// Download one candidate's media into `downloads`.
///
/// A local source already holds its file (`media_paths` is populated by the
/// listing); every other source is asked for the download. The shipped engine
/// does the same: `_process_video` calls `source.download(video.video_id, …)`
/// for every source, and the local source's `download` copies the file it
/// already knows.
pub fn download_candidate(
    service: &SourceService,
    video: &VideoMetadata,
    downloads: &Path,
) -> Result<String, String> {
    if let Some(path) = video.media_paths.first() {
        return Ok(path.clone());
    }
    service.download(&video.source_platform, &video.video_id, downloads)
}

/// The `PostRequest` one candidate becomes.
///
/// `media` is the file the download produced; `targets` is the destination set
/// the command resolved, so a candidate is never published to a destination the
/// command did not resolve.
#[must_use]
pub fn request_for(video: &VideoMetadata, media: &str, targets: &[String]) -> PostRequest {
    PostRequest {
        media_paths: vec![media.to_owned()],
        body: video.caption.clone(),
        content_type: Some(video.content_type.clone()),
        platforms: Some(targets.to_vec()),
        all_connected: false,
        visibility: None,
        video_mode: None,
        caption_for: std::collections::BTreeMap::new(),
        now: false,
        // The shipped engine keys `posted_videos` by the source's own id.
        record_id: Some(video.video_id.clone()),
        // The record the shipped engine creates for a FAILED attempt carries
        // `source_platform: ""` (`_record_failure_inner` does not know the
        // source), so the batch path states nothing and lets the sink write the
        // shipped empty string. A SUCCESSFUL run records the source through
        // `record_published_post`'s own `source_platform` argument.
        source_platform: None,
    }
}

/// The anti-bot gate's answer for a batch candidate, when the window is closed.
///
/// The shipped `upload_to_platform` asks `AntiBotProtection.should_post_now()`
/// before it encodes or uploads, and returns
/// `UploadResult(success=False, error="Outside posting hours (8am-11pm),
/// deferred", metadata={"deferred": True, "resume_after": <iso>})`. The batch
/// commands reach it with `ignore_window=False`, so outside 08:00–23:00 local
/// every destination of every candidate fails with that sentence — nothing is
/// queued, and the batch verdict reads the row as a non-attempt (the shipped
/// `attempted()` drops a `metadata.deferred` row), so `run`/`backfill` exit 0.
///
/// `None` means "the window is open, publish".
#[must_use]
pub fn batch_window_refusal(
    env: &dyn Fn(&str) -> Option<String>,
    targets: &[String],
) -> Option<LiveOutcome> {
    batch_window_refusal_for(env, targets, targets, &[])
}

/// The anti-bot gate's answer for a batch candidate, with the connected set and
/// the destinations the engine already recorded as posted.
///
/// `targets` is the set the caller REQUESTED (the shipped `post_manual`'s
/// `platforms` argument), `connected` is the set that actually has an uploader,
/// and `already_posted` is the set `state.is_video_posted` settled before the
/// gate. The shipped `_process_video` walks its destinations in order and, for
/// each one:
///
/// * records `UploadResult(success=True, metadata={"already_posted": True})`
///   when the post is already live (`engine.py:726`) — the gate is never asked;
/// * records `skipped_unconnected_result` when there is no uploader
///   (`engine.py:832-836`) — the gate is never asked;
/// * otherwise reaches `upload_to_platform`, which asks the anti-bot gate and
///   fails with `Outside posting hours (8am-11pm), deferred`.
///
/// Asking the gate with the requested set alone stamped a gate failure onto a
/// destination that was already live or never connected, which is a different
/// document from the shipped one.
///
/// `None` means "the window is open, publish".
#[must_use]
pub fn batch_window_refusal_for(
    env: &dyn Fn(&str) -> Option<String>,
    targets: &[String],
    connected: &[String],
    already_posted: &[String],
) -> Option<LiveOutcome> {
    batch_window_refusal_with(env, targets, connected, already_posted, &[])
}

/// The anti-bot gate's answer for a batch candidate, with the destinations the
/// plan already refused on their own merits.
///
/// `unsupported` is the set the shipped `_content_refusal` settles BEFORE
/// `upload_to_platform` is ever called (`engine.py:143`): a destination whose
/// content profile cannot publish this format is refused with
/// `UNSUPPORTED_FORMAT` / `THREADS_NEEDS_URL` and never reaches the anti-bot
/// gate. Asking the gate about it stamped `Outside posting hours (8am-11pm),
/// deferred` onto a destination the shipped engine had already refused for a
/// reason that has nothing to do with the clock — and, because the gate's row
/// carries `metadata.deferred`, the batch verdict read it as a non-attempt and
/// exited 0 where the shipped engine exits 10.
///
/// `None` means "the window is open, publish".
#[must_use]
pub fn batch_window_refusal_with(
    env: &dyn Fn(&str) -> Option<String>,
    targets: &[String],
    connected: &[String],
    already_posted: &[String],
    unsupported: &[String],
) -> Option<LiveOutcome> {
    batch_window_refusal_for_format(
        env,
        targets,
        connected,
        already_posted,
        unsupported,
        "video",
    )
}

/// The anti-bot gate's answer for a batch candidate, with the destinations the
/// plan already refused on their own merits AND the format the candidate is
/// publishing.
///
/// `content_type` is the route the shipped engine's own `_content_refusal` was
/// asked with: `post_manual` asks `"video"`, `post_manual_image` asks `"image"`
/// and `post_text` asks `"text"`. The refusal row's sentence and its
/// `metadata.content_type` both name it.
#[must_use]
pub fn batch_window_refusal_for_format(
    env: &dyn Fn(&str) -> Option<String>,
    targets: &[String],
    connected: &[String],
    already_posted: &[String],
    unsupported: &[String],
    content_type: &str,
) -> Option<LiveOutcome> {
    let now = crate::now(env);
    let window = crate::window::PostingWindow::local(now);
    if window.is_open() {
        return None;
    }
    // `AntiBotProtection.next_posting_time()` is a LOCAL datetime — the same
    // clock `_get_local_time` reads — and `upload_to_platform` renders it with
    // `datetime.isoformat()`. That value is NAIVE in production (`datetime.now()`
    // with no `XPST_NOW_MS`) and AWARE under a pinned clock
    // (`pinned.astimezone()`), so the sentence carries the machine's own offset
    // only when the clock is pinned. Rendering the offset unconditionally made
    // the Rust document a different one from the shipped engine's for the same
    // instant, and no row could see it because every batch row pins the clock.
    let resume = window.next_opening(&now.to_zoned_datetime(crate::window::local_zone()));
    let resume_after = crate::window::resume_after_isoformat(&resume, clock_is_pinned(env));
    let mut report = xpst_pipeline::pipeline::PlanReport::from_entries("window", Vec::new());
    for platform in targets {
        // The shipped `post_manual` asks whether an uploader exists BEFORE it
        // asks the content profile (`engine.py:832-836` then `:838`), so a
        // requested-but-unconnected destination is `skipped_unconnected_result`
        // even when it could not take the format either.
        let entry = if already_posted.contains(platform) {
            // `state.is_video_posted` settled it before the gate: the shipped
            // `_process_video` records an `already_posted` no-op and moves on.
            let mut entry = xpst_pipeline::pipeline::DestinationReport::from_outcome(
                platform.clone(),
                xpst_pipeline::outcome::DestinationOutcome::SkippedDuplicate(
                    xpst_pipeline::outcome::DuplicateOutcome {
                        existing_post_id: None,
                        detail: None,
                    },
                ),
            );
            entry.attempted_this_run = false;
            entry
        } else if !connected.contains(platform) {
            // Requested but not connected: the shipped `post_manual` records
            // `skipped_unconnected_result` and never reaches the gate.
            let mut entry = xpst_pipeline::pipeline::DestinationReport::from_outcome(
                platform.clone(),
                skipped_unconnected_outcome(platform),
            );
            entry.attempted_this_run = false;
            entry
        } else if unsupported.contains(platform) {
            // `_content_refusal` settled it before `upload_to_platform`: the
            // destination cannot publish this format, so the anti-bot gate is
            // never asked and the row is the format refusal, not a deferral.
            let mut entry = xpst_pipeline::pipeline::DestinationReport::from_outcome(
                platform.clone(),
                unsupported_format_outcome(platform, content_type),
            );
            entry.attempted_this_run = false;
            entry
        } else {
            xpst_pipeline::pipeline::DestinationReport::from_outcome(
                platform.clone(),
                xpst_pipeline::outcome::DestinationOutcome::Failed(
                    xpst_pipeline::outcome::FailedOutcome {
                        class: xpst_pipeline::outcome::FailureClass::Retryable,
                        code: String::new(),
                        detail: BATCH_WINDOW_SENTENCE.to_owned(),
                        attempts: 0,
                        metadata: serde_json::json!({
                            "deferred": true,
                            "resume_after": resume_after,
                        }),
                        declared_retryable: false,
                    },
                ),
            )
        };
        report.push_entry(entry);
    }
    let states: Vec<Value> = targets
        .iter()
        .map(|platform| {
            if already_posted.contains(platform) {
                serde_json::json!({
                    "platform": platform,
                    "state": "posted",
                    "reason": Value::Null,
                    "is_failure": false,
                    "resume_after": Value::Null,
                    "connect_command": Value::Null,
                })
            } else if !connected.contains(platform) {
                serde_json::json!({
                    "platform": platform,
                    "state": "skipped_unconnected",
                    "reason": skipped_unconnected_sentence(platform),
                    "is_failure": false,
                    "resume_after": Value::Null,
                    "connect_command": format!("xpst connect {platform}"),
                })
            } else if unsupported.contains(platform) {
                serde_json::json!({
                    "platform": platform,
                    "state": "unsupported_format",
                    "reason": unsupported_format_sentence(platform, content_type),
                    "is_failure": false,
                    "resume_after": Value::Null,
                    "connect_command": Value::Null,
                })
            } else {
                serde_json::json!({
                    "platform": platform,
                    "state": "failed",
                    "reason": BATCH_WINDOW_SENTENCE,
                    "is_failure": true,
                    "resume_after": resume_after,
                    "connect_command": Value::Null,
                })
            }
        })
        .collect();
    Some(LiveOutcome::Published {
        composition: Box::new(crate::compose::Composition::window_refusal(targets)),
        report: Box::new(report),
        states,
        status: "failed".to_owned(),
        video_id: String::new(),
        caption: String::new(),
        captions: std::collections::BTreeMap::new(),
        rate_limits: Vec::new(),
        cooldown_write_error: None,
        now_ms: now.as_millisecond(),
    })
}

/// The resume instant a window refusal carries, when it is one.
///
/// `schedule run`'s fire path is the one batch surface that REQUEUES on a
/// deferral (the shipped `cli.py:6839` G11 branch: every row deferred → back to
/// `pending` with the window's own resume instant, never `failed`), so it needs
/// the instant the gate named.
///
/// The shipped branch parses the gate's string with `datetime.fromisoformat`,
/// which yields a NAIVE value in production (the gate's own value is naive
/// there) and an AWARE one under a pinned clock. `ScheduleManager.requeue` then
/// runs it through `to_utc`, which reads a naive value as LOCAL wall clock — so
/// the naive case must be resolved in the machine's zone, not in UTC.
#[must_use]
pub fn window_resume_after(outcome: &LiveOutcome) -> Option<jiff::Timestamp> {
    let LiveOutcome::Published { report, .. } = outcome else {
        return None;
    };
    report.entries().iter().find_map(|entry| {
        let Some(xpst_pipeline::outcome::DestinationOutcome::Failed(failed)) =
            entry.outcome.as_ref()
        else {
            return None;
        };
        failed
            .metadata
            .get("resume_after")
            .and_then(Value::as_str)
            .and_then(parse_resume_instant)
    })
}

/// `datetime.fromisoformat(...)` + `to_utc(...)`: an offset-bearing string is an
/// instant, a naive one is LOCAL wall clock.
#[must_use]
pub fn parse_resume_instant(raw: &str) -> Option<jiff::Timestamp> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(instant) = text.parse::<jiff::Timestamp>() {
        return Some(instant);
    }
    let civil: jiff::civil::DateTime = text.parse().ok()?;
    civil
        .to_zoned_datetime(crate::window::local_zone())
        .ok()
        .map(|zoned| zoned.timestamp())
}

/// The shipped `upload_to_platform` anti-bot sentence.
pub const BATCH_WINDOW_SENTENCE: &str = "Outside posting hours (8am-11pm), deferred";

/// The shipped `skipped_unconnected_result` sentence for one destination.
///
/// `engine.py:74` builds it for a requested-but-unconnected destination, and
/// `merge_plan_destinations` reuses the same helper — so the batch document and
/// the manual `post` document carry one sentence, not two.
#[must_use]
pub fn skipped_unconnected_sentence(platform: &str) -> String {
    format!(
        "SKIPPED_UNCONNECTED: {platform} is not connected, so nothing was published there. \
         Connect it with `xpst connect {platform}`."
    )
}

/// The shipped `skipped_unconnected_result(platform)` as a pipeline outcome.
///
/// `UploadResult(success=False, error=<sentence>, retryable=False,
/// metadata={state: skipped_unconnected, skipped_unconnected: True,
/// connect_command: "xpst connect <p>"})`. The batch path builds it for every
/// requested destination the plan decided against, because the shipped
/// `post_manual` records one row per requested platform and only then asks
/// whether an uploader exists (`engine.py:832-836`, the R3 "a row, not a silent
/// drop" rule). Without it a requested-but-unconnected destination vanished from
/// the batch document entirely.
#[must_use]
pub fn skipped_unconnected_outcome(platform: &str) -> xpst_pipeline::outcome::DestinationOutcome {
    xpst_pipeline::outcome::DestinationOutcome::Refused(xpst_pipeline::outcome::RefusedOutcome {
        code: "SKIPPED_UNCONNECTED".to_owned(),
        detail: skipped_unconnected_sentence(platform),
        source: xpst_pipeline::outcome::RefusalSource::Plan,
        retry_after_ms: None,
        metadata: serde_json::json!({
            "state": "skipped_unconnected",
            "skipped_unconnected": true,
            "connect_command": format!("xpst connect {platform}"),
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
        plan_state: Some(xpst_core::plan::DestinationState::SkippedUnconnected),
    })
}

/// The shipped `_content_refusal(platform, content_type)` sentence for one
/// destination, or `None` when the destination can publish the format.
///
/// `engine.py:143`: the capability answer comes from the content registry, so a
/// destination that cannot publish this format is refused BEFORE its uploader is
/// called and the row says `unsupported_format` — never a generic upload failure
/// and never the anti-bot gate's deferral.
///
/// This is the CONTENT-TYPE half only. A destination that implements video but
/// cannot take a local file (Threads) passes this check and is refused later, by
/// its own uploader, AFTER the anti-bot gate — which is why the gate's sentence
/// is the shipped one for it outside the window.
///
/// The format is a PARAMETER because the shipped engine asks the same question
/// for every route: `post_manual` asks `"video"`, `post_manual_image` asks
/// `"image"` and `post_text` asks `"text"`, and the sentence names the format
/// (`youtube cannot publish text posts (supports: video)`). Hardcoding `video`
/// made a scheduled TEXT entry to YouTube report no row at all.
#[must_use]
pub fn unsupported_format_sentence(platform: &str, content_type: &str) -> Option<String> {
    let profile = xpst_core::content::content_profile(platform)?;
    let wanted = match content_type.trim().to_ascii_lowercase().as_str() {
        "video" => xpst_core::content::ContentType::Video,
        "image" => xpst_core::content::ContentType::Image,
        "carousel" => xpst_core::content::ContentType::Carousel,
        "text" => xpst_core::content::ContentType::Text,
        "thread" => xpst_core::content::ContentType::Thread,
        // `_content_refusal` returns `None` for a spelling it cannot coerce.
        _ => return None,
    };
    // The SHIPPED engine's implemented set (`python_implemented`), not this
    // engine's: `_content_refusal` asks `xpst.content`'s profile, and a
    // destination this build has no provider for (Threads) is still one the
    // shipped engine implements — it refuses it later, in its own uploader.
    if profile.python_implemented.contains(&wanted) {
        return None;
    }
    let supported = {
        let mut names: Vec<&str> = profile
            .python_implemented
            .iter()
            .map(|item| item.as_str())
            .collect();
        names.sort_unstable();
        if names.is_empty() {
            "nothing".to_owned()
        } else {
            names.join(", ")
        }
    };
    Some(format!(
        "UNSUPPORTED_FORMAT: {platform} cannot publish {} posts (supports: {supported}); \
         nothing was uploaded.",
        wanted.as_str()
    ))
}

/// The shipped `_content_refusal(platform, "video")` sentence — the batch
/// commands' own question.
#[must_use]
pub fn unsupported_video_sentence(platform: &str) -> Option<String> {
    unsupported_format_sentence(platform, "video")
}

/// The shipped `unsupported_format_result` sentence for a plan refusal, read
/// from the outcome's own `metadata.content_type`.
///
/// `unsupported_format_outcome` records the format it was asked about, so a
/// renderer does not have to guess it back: a text entry to YouTube must read
/// `cannot publish text posts`, not `video posts`.
#[must_use]
pub fn unsupported_format_detail(
    platform: &str,
    refused: &xpst_pipeline::outcome::RefusedOutcome,
) -> Option<String> {
    let content_type = refused
        .metadata
        .get("content_type")
        .and_then(Value::as_str)?;
    unsupported_format_sentence(platform, content_type)
}

/// The shipped `unsupported_format_result` as a pipeline outcome.
///
/// `UploadResult(success=False, error=<sentence>, retryable=False,
/// metadata={state: unsupported_format, unsupported_format: True,
/// content_type: "video"})` — the row `_content_refusal` records before
/// `upload_to_platform` is reached.
#[must_use]
pub fn unsupported_format_outcome(
    platform: &str,
    content_type: &str,
) -> xpst_pipeline::outcome::DestinationOutcome {
    let detail = unsupported_format_sentence(platform, content_type).unwrap_or_else(|| {
        format!(
            "UNSUPPORTED_FORMAT: {platform} cannot publish {content_type} posts; nothing was \
             uploaded."
        )
    });
    xpst_pipeline::outcome::DestinationOutcome::Refused(xpst_pipeline::outcome::RefusedOutcome {
        code: "UNSUPPORTED_FORMAT".to_owned(),
        detail,
        source: xpst_pipeline::outcome::RefusalSource::Plan,
        retry_after_ms: None,
        metadata: serde_json::json!({
            "state": "unsupported_format",
            "unsupported_format": true,
            "content_type": content_type,
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
        plan_state: Some(xpst_core::plan::DestinationState::UnsupportedFormat),
    })
}

/// The requested destinations that cannot publish VIDEO at all, in request
/// order.
///
/// `backfill` and `failures retry` publish through `post_manual`, which asks
/// `_content_refusal` before `upload_to_platform`, so a destination whose
/// profile does not implement video is refused there and the anti-bot gate is
/// never asked about it.
///
/// **`run`/`watch`/`xpst_run` have no content refusal.** The shipped
/// `check_and_post` → `_process_video` goes straight to `upload_to_platform`,
/// which asks the gate first and only then encodes — so a text-only destination
/// gets the gate's deferral outside the window and the encoder's own
/// `Encoding failed: Unknown platform: <p>` inside it (see
/// [`encoding_failure_outcome`]). Passing this set on the `run` path stamped
/// `UNSUPPORTED_FORMAT` onto a destination the shipped run had not refused.
#[must_use]
pub fn unsupported_video_destinations(targets: &[String]) -> Vec<String> {
    unsupported_destinations_for(targets, "video")
}

/// The requested destinations that cannot publish `content_type`, in request
/// order — the shipped `_content_refusal(platform, content_type)` set.
///
/// `schedule run` asks this with the ENTRY's own route: a text entry fires
/// through `post_text`, which asks `_content_refusal(platform, "text")`, so a
/// text entry to a video-only destination is a `UNSUPPORTED_FORMAT` row naming
/// the text format — not a silent drop.
#[must_use]
pub fn unsupported_destinations_for(targets: &[String], content_type: &str) -> Vec<String> {
    targets
        .iter()
        .filter(|platform| unsupported_format_sentence(platform, content_type).is_some())
        .cloned()
        .collect()
}

/// The row the shipped `upload_to_platform` produces for a destination this
/// build has no ENCODER profile for.
///
/// `_encoding_config` raises `ValueError(f"Unknown platform: {platform}")` for
/// anything outside youtube/instagram/x/tiktok/threads/facebook, and
/// `upload_to_platform` catches it as `Encoding failed: <sentence>`. That is the
/// shipped sentence for a Bluesky video attempt on the `run` path — the content
/// gate never sees it, because `_process_video` does not ask `_content_refusal`.
#[must_use]
pub fn encoding_failure_outcome(platform: &str) -> xpst_pipeline::outcome::DestinationOutcome {
    xpst_pipeline::outcome::DestinationOutcome::Failed(xpst_pipeline::outcome::FailedOutcome {
        class: xpst_pipeline::outcome::FailureClass::Permanent,
        code: String::new(),
        detail: format!("Encoding failed: Unknown platform: {platform}"),
        attempts: 0,
        metadata: serde_json::Value::Object(serde_json::Map::new()),
        declared_retryable: false,
    })
}

/// Replace the gate's deferral with the encoder's own sentence for every
/// destination this build has no encoder profile for.
///
/// The shipped `run` path (`check_and_post` → `_process_video` →
/// `upload_to_platform`) asks the anti-bot gate FIRST and encodes second, so
/// INSIDE the window a text-only destination never reaches the gate's answer:
/// `_encoding_config` raises `Unknown platform: <p>` and the row is
/// `Encoding failed: …`. Outside the window the gate answers first and the row
/// is the deferral — which is why the caller only applies this when the window
/// is open.
///
/// `already_posted` is the set the shipped `_process_video` settles BEFORE
/// `upload_to_platform` (`state.is_video_posted`, `engine.py:726`): an
/// already-live destination is an `already_posted` no-op and never reaches the
/// encoder, so its row must keep the duplicate verdict.
#[must_use]
pub fn with_encoding_failures(
    outcome: LiveOutcome,
    targets: &[String],
    connected: &[String],
    already_posted: &[String],
) -> LiveOutcome {
    let LiveOutcome::Published {
        composition,
        report,
        states,
        status,
        video_id,
        caption,
        captions,
        rate_limits,
        cooldown_write_error,
        now_ms,
    } = outcome
    else {
        return outcome;
    };
    let mut report = *report;
    let mut states = states;
    for platform in targets {
        if !connected.contains(platform)
            || already_posted.contains(platform)
            || unsupported_video_sentence(platform).is_none()
        {
            continue;
        }
        let row = encoding_failure_outcome(platform);
        let index = report
            .entries()
            .iter()
            .position(|entry| &entry.platform == platform);
        let mut entry =
            xpst_pipeline::pipeline::DestinationReport::from_outcome(platform.clone(), row.clone());
        // The shipped `upload_to_platform` DID run for this destination (it
        // reached the encoder), so the row is an attempt.
        entry.attempted_this_run = true;
        match index {
            Some(index) => report.replace_entry(index, entry),
            None => report.push_entry(entry),
        }
        if let Some(state) = states
            .iter_mut()
            .find(|state| state.get("platform").and_then(Value::as_str) == Some(platform.as_str()))
        {
            *state = serde_json::json!({
                "platform": platform,
                "state": "failed",
                "reason": format!("Encoding failed: Unknown platform: {platform}"),
                "is_failure": true,
                "resume_after": Value::Null,
                "connect_command": Value::Null,
            });
        }
    }
    LiveOutcome::Published {
        composition,
        report: Box::new(report),
        states,
        status,
        video_id,
        caption,
        captions,
        rate_limits,
        cooldown_write_error,
        now_ms,
    }
}

/// The destinations the plan refused on their own merits, in plan order.
///
/// `_content_refusal` settles a destination whose content profile cannot publish
/// the format BEFORE `upload_to_platform` runs, so the anti-bot gate is never
/// asked about it. A batch command that asked the gate with the whole requested
/// set stamped `Outside posting hours (8am-11pm), deferred` onto a destination
/// the shipped engine had already refused for a reason that has nothing to do
/// with the clock — and the gate's `metadata.deferred` made the batch verdict
/// read it as a non-attempt (exit 0 where the shipped engine exits 10).
///
/// Only the CONTENT-TYPE refusal counts. A destination the plan refused for a
/// media-transport reason (Threads) implements video and is refused by its own
/// uploader after the gate, so it stays in the gate's set.
#[must_use]
pub fn unsupported_destinations(composition: &crate::compose::Composition) -> Vec<String> {
    composition
        .route_plan
        .destinations
        .iter()
        .filter(|item| item.state == xpst_core::plan::DestinationState::UnsupportedFormat.as_str())
        .filter(|item| {
            unsupported_format_sentence(&item.platform, &composition.detected_content_type)
                .is_some()
        })
        .map(|item| item.platform.clone())
        .collect()
}

/// The destinations a batch candidate still has to attempt, in request order.
///
/// The shipped `post_manual` asks `state.is_video_posted` per destination
/// BEFORE it builds an uploader (`engine.py:726`), so a destination that already
/// carries the post is an `already_posted` no-op and never reaches
/// `upload_to_platform` — and therefore never reaches the anti-bot gate. A batch
/// command that asked the gate with the whole requested set stamped a gate
/// failure onto a destination that was already live.
///
/// `record_id` is the `state.json` key the candidate publishes under (the
/// source's own `video_id` for `run`/`watch`, the file-derived key for
/// `backfill`/`failures retry`). A destination is settled when its `posted_to`
/// entry is a live post — the same question `publish_live_with` asks.
#[must_use]
pub fn still_missing(state: &Value, record_id: &str, targets: &[String]) -> Vec<String> {
    let posted = state
        .get("posted_videos")
        .and_then(|videos| videos.get(record_id))
        .and_then(|video| video.get("posted_to"));
    targets
        .iter()
        .filter(|platform| {
            !posted
                .and_then(|posted| posted.get(platform.as_str()))
                .is_some_and(|entry| {
                    !xpst_state::PostEntry::value_is_empty(entry)
                        && xpst_state::PostEntry::value_is_live(entry)
                })
        })
        .cloned()
        .collect()
}

/// The batch document's destination rows, with the plan's non-attempted
/// destinations merged in.
///
/// `merge_plan_destinations` (`route_plan.py:827`): an execution consumes only
/// the plan's `posting_destinations`, and every destination the plan decided
/// against still appears in the result with its canonical state — so an
/// unconnected or unsupported destination is never a silent drop and never a
/// fabricated upload failure. The shipped `post_manual` reaches the same
/// document from the other side (it records a row per requested platform and
/// asks whether an uploader exists), which is why the two agree.
///
/// A destination the report already carries keeps the report's row: the plan's
/// verdict is only a fallback for a destination nothing attempted.
pub fn merge_plan_destinations(
    report: &mut xpst_pipeline::pipeline::PlanReport,
    composition: &crate::compose::Composition,
) {
    use xpst_core::plan::DestinationState;
    use xpst_pipeline::outcome::DestinationOutcome;
    use xpst_pipeline::pipeline::DestinationReport;

    for item in &composition.route_plan.destinations {
        // A destination the pipeline actually ATTEMPTED keeps the pipeline's
        // row: the uploader's own sentence is the shipped document for it
        // (Threads' `THREADS_NEEDS_URL: …` from its uploader, not the planner's
        // envelope-bearing line). Only a destination nothing attempted is
        // completed from the plan.
        let attempted = report
            .entries()
            .iter()
            .find(|entry| entry.platform == item.platform)
            .is_some_and(|entry| entry.attempted_this_run);
        if attempted {
            continue;
        }
        let code = item
            .blockers
            .first()
            .map(|blocker| blocker.code.clone())
            .unwrap_or_default();
        let detail = if code.is_empty() || item.reason.starts_with(&code) {
            item.reason.clone()
        } else {
            format!("{code}: {}", item.reason)
        };
        let outcome = match item.state.as_str() {
            "skipped_unconnected" => Some(skipped_unconnected_outcome(&item.platform)),
            // The shipped `unsupported_format_result` sentence, not the
            // planner's: `_content_refusal` builds it from the content registry
            // and never appends the destination's envelope.
            "unsupported_format"
                if unsupported_format_sentence(
                    &item.platform,
                    &composition.detected_content_type,
                )
                .is_some() =>
            {
                Some(unsupported_format_outcome(
                    &item.platform,
                    &composition.detected_content_type,
                ))
            }
            // A destination the SHIPPED engine implements but this build has no
            // provider for (Threads): the shipped document is its uploader's own
            // refusal (`THREADS_NEEDS_URL: …`), not the planner's envelope line.
            "unsupported_format"
                if xpst_core::preflight::media_transport_blocker(&item.platform, "local.mp4")
                    .is_some() =>
            {
                let (code, message) =
                    xpst_core::preflight::media_transport_blocker(&item.platform, "local.mp4")
                        .unwrap_or_default();
                Some(DestinationOutcome::Refused(
                    xpst_pipeline::outcome::RefusedOutcome {
                        code: code.to_owned(),
                        detail: format!("{code}: {message}"),
                        source: xpst_pipeline::outcome::RefusalSource::Provider,
                        retry_after_ms: None,
                        metadata: serde_json::Map::new(),
                        plan_state: Some(DestinationState::UnsupportedFormat),
                    },
                ))
            }
            "unsupported_format" => Some(DestinationOutcome::Refused(
                xpst_pipeline::outcome::RefusedOutcome {
                    code,
                    detail,
                    source: xpst_pipeline::outcome::RefusalSource::Plan,
                    retry_after_ms: None,
                    metadata: serde_json::Map::new(),
                    plan_state: Some(DestinationState::UnsupportedFormat),
                },
            )),
            "refused_visibility" => Some(DestinationOutcome::Refused(
                xpst_pipeline::outcome::RefusedOutcome {
                    code,
                    detail,
                    source: xpst_pipeline::outcome::RefusalSource::Plan,
                    retry_after_ms: None,
                    metadata: serde_json::Map::new(),
                    plan_state: Some(DestinationState::RefusedVisibility),
                },
            )),
            // A destination the plan WOULD publish to but nothing attempted is
            // not a plan skip: it is a gap in the execution, and inventing a
            // row for it would be a fabricated outcome.
            _ => None,
        };
        let Some(outcome) = outcome else {
            continue;
        };
        // The plan's canonical row WINS over the pipeline's own sentence for the
        // same destination: `merge_plan_destinations` builds it from the engine's
        // helper (`skipped_unconnected_result`), so a disabled destination reads
        // `SKIPPED_UNCONNECTED: …` rather than the planner's `PLATFORM_DISABLED:
        // …`. The pipeline refuses a disabled destination itself, so the row is
        // usually already there and must be REPLACED, not skipped.
        let existing = report
            .entries()
            .iter()
            .position(|entry| entry.platform == item.platform);
        match existing {
            Some(index) => {
                // A destination the pipeline actually ATTEMPTED keeps the
                // pipeline's row: the uploader's own sentence is the shipped
                // document for it (Threads' `THREADS_NEEDS_URL: …` from its
                // uploader, not the planner's envelope-bearing line). Only a
                // destination nothing attempted is replaced by the plan's row.
                if report.entries()[index].attempted_this_run {
                    continue;
                }
                let mut entry = DestinationReport::from_outcome(item.platform.clone(), outcome);
                // The plan decided against it, so this run did not call a
                // provider — even if the pipeline had a row for it.
                entry.attempted_this_run = false;
                report.replace_entry(index, entry);
            }
            None => {
                let mut entry = DestinationReport::from_outcome(item.platform.clone(), outcome);
                entry.attempted_this_run = false;
                report.push_entry(entry);
            }
        }
    }
}

/// The batch document's destination rows for a run that never reached the
/// pipeline (the anti-bot gate refused it, or the adapters could not be built).
///
/// The shipped `post_manual` records a row per REQUESTED platform, in request
/// order: an unconnected one is `skipped_unconnected_result`, a connected one
/// reaches `upload_to_platform` and gets the gate's sentence. Building the rows
/// from the requested set (not from the plan's posting set) is what keeps the
/// unconnected destination in the document.
#[must_use]
pub fn requested_rows(
    targets: &[String],
    connected: &[String],
    connected_outcome: impl Fn(&str) -> xpst_pipeline::outcome::DestinationOutcome,
) -> Vec<xpst_pipeline::pipeline::DestinationReport> {
    targets
        .iter()
        .map(|platform| {
            let outcome = if connected.contains(platform) {
                connected_outcome(platform)
            } else {
                skipped_unconnected_outcome(platform)
            };
            xpst_pipeline::pipeline::DestinationReport::from_outcome(platform.clone(), outcome)
        })
        .collect()
}

/// Whether the caller's clock came from `XPST_NOW_MS`.
///
/// `anti_bot._get_local_time` returns an AWARE local datetime when the variable
/// is set and parses, and a NAIVE `datetime.now()` when it is unset (or
/// unparseable). The gate's `resume_after` is that value's `.isoformat()`, so
/// the awareness is part of the document.
#[must_use]
pub fn clock_is_pinned(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env("XPST_NOW_MS")
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .is_some()
}

/// Stamp a candidate's own identity onto a window refusal.
///
/// The shipped `CrossPostResult` carries the source's `video_id` and the
/// caption, and `_result_to_dict` serves both — so a batch row for a refused
/// candidate names the video it was about, not an empty string.
#[must_use]
pub fn with_candidate_identity(
    outcome: &LiveOutcome,
    video_id: &str,
    caption: &str,
) -> LiveOutcome {
    match outcome {
        LiveOutcome::Published {
            composition,
            report,
            states,
            status,
            captions,
            rate_limits,
            cooldown_write_error,
            now_ms,
            ..
        } => LiveOutcome::Published {
            composition: composition.clone(),
            report: report.clone(),
            states: states.clone(),
            status: status.clone(),
            video_id: video_id.to_owned(),
            caption: caption.to_owned(),
            captions: captions.clone(),
            rate_limits: rate_limits.clone(),
            cooldown_write_error: cooldown_write_error.clone(),
            now_ms: *now_ms,
        },
        other => other.clone(),
    }
}

/// Drive a publish from a synchronous caller, on the caller's runtime or a fresh
/// one.
///
/// The MCP server calls a tool handler from inside its own tokio runtime, where
/// a bare `block_on` panics ("cannot block the current thread from within a
/// runtime") and the server then never answers. `block_in_place` hands the
/// worker's other tasks to a sibling thread first, which is what the previous
/// per-tool `publish()` did.
///
/// Two shapes matter here:
///
/// * the future is built INSIDE the closure, because `publish_live_with`'s
///   future is not `Send` (it borrows the context's `dyn Fn` fields) while the
///   closure that captures `&LiveContext` is;
/// * a runtime built here is built AND dropped on the blocking thread: a
///   `Runtime` dropped inside an async context panics with "Cannot drop a
///   runtime in a context where blocking is not allowed", which kills the
///   worker and leaves the client waiting.
pub fn drive<F, Fut>(runtime: Option<&tokio::runtime::Runtime>, publish: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    let in_async = tokio::runtime::Handle::try_current().is_ok();
    match (runtime, in_async) {
        (Some(runtime), true) => tokio::task::block_in_place(|| runtime.block_on(publish())),
        (Some(runtime), false) => runtime.block_on(publish()),
        (None, true) => tokio::task::block_in_place(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime");
            runtime.block_on(publish())
        }),
        (None, false) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime");
            runtime.block_on(publish())
        }
    }
}

/// Download, compose and publish one candidate.
pub fn publish_candidate(
    context: &BatchContext<'_>,
    service: &SourceService,
    video: &VideoMetadata,
    targets: &[String],
    downloads: &Path,
) -> CandidateRun {
    let media = match download_candidate(service, video, downloads) {
        Ok(path) => path,
        Err(error) => {
            return CandidateRun {
                video_id: video.video_id.clone(),
                caption: video.caption.clone(),
                media_path: None,
                download_error: Some(error),
                outcome: None,
            };
        }
    };
    let request = request_for(video, &media, targets);
    let outcome = publish_request(context, &request);
    CandidateRun {
        video_id: video.video_id.clone(),
        caption: video.caption.clone(),
        media_path: Some(media),
        download_error: None,
        outcome: Some(outcome),
    }
}

/// Drive one `PostRequest` through the composition root.
///
/// The adapter factory is the one `post` and `xpst_post` build
/// (`build_live_adapter`), so a missing credential is still the uploader's own
/// per-destination failure rather than a preflight refusal.
///
/// **The batch surfaces never defer.** The shipped `check_and_post`,
/// `engine.backfill` and `execute_failure_retry` all reach `upload_to_platform`
/// with `ignore_window=False`, so outside 08:00–23:00 the anti-bot gate answers
/// `Outside posting hours (8am-11pm), deferred` as a FAILED row and nothing is
/// queued. Only the manual surfaces (`post`, `xpst_post`) queue. A batch command
/// that deferred wrote a `schedule.json` the shipped engine never writes and
/// reported `video_id: null` with no destination rows.
pub fn publish_request(context: &BatchContext<'_>, request: &PostRequest) -> LiveOutcome {
    let now = crate::now(context.env);
    let account = |platform: &str| {
        let handle = context.view.python_text(platform, "username");
        if handle.trim().is_empty() {
            "default".to_owned()
        } else {
            handle
        }
    };
    let live_adapters = live_adapters(context.view, context.config_dir);
    let adapters: &AdapterFactory<'_> = match context.adapters {
        Some(injected) => injected,
        None => &live_adapters,
    };
    let live = LiveContext {
        host: context.host,
        config_dir: context.config_dir,
        env: context.env,
        now_ms: now.as_millisecond(),
        now: now.to_zoned_datetime(crate::window::local_zone()),
        account: &account,
        owner: context.owner,
        shape: context.shape,
        adapters,
        defer_outside_window: false,
    };
    drive(context.runtime, || publish_live_with(&live, request))
}

/// The batch rule's view of a candidate's outcome.
///
/// The `video_id` is the SOURCE's own id, because that is what the shipped
/// `batch_outcome` stamps on `failed_destinations[].video_id` (it reads
/// `result.video_id` from the `CrossPostResult`). A synthetic `result-<n>` makes
/// the failure summary name a video that does not exist.
#[must_use]
pub fn batch_result(run: &CandidateRun) -> crate::batch::BatchResult {
    match &run.outcome {
        Some(outcome) => crate::batch::result_from_live(&run.video_id, outcome),
        // A candidate whose download failed never reached a destination: the
        // shipped engine returns an empty `CrossPostResult` for it, which the
        // batch rule reads as "no destination was attempted" (exit 10).
        None => crate::batch::BatchResult {
            video_id: run.video_id.clone(),
            rows: Vec::new(),
        },
    }
}

/// The `{source, error}` document a download failure contributes.
#[must_use]
pub fn download_failure(run: &CandidateRun) -> Option<Value> {
    run.download_error.as_ref().map(|error| {
        serde_json::json!({
            "video_id": run.video_id,
            "error": error,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An instant that is 02:00 in the PROCESS's own zone, so the window is
    /// closed whatever zone the runner is in.
    ///
    /// A hardcoded epoch is a zone-dependent test: `2026-12-09T09:00Z` is 02:00
    /// in `America/Denver` (closed) but 09:00 in `UTC` (open), which is how these
    /// three tests went red on a UTC CI runner while passing locally.
    fn outside_instant() -> String {
        let zone = crate::window::local_zone();
        let date = jiff::civil::date(2026, 12, 9);
        let local = date
            .at(2, 0, 0, 0)
            .to_zoned_datetime(zone)
            .expect("02:00 exists on 2026-12-09 in every zone this test runs in");
        local.timestamp().as_millisecond().to_string()
    }

    /// An instant that is 16:00 in the PROCESS's own zone (inside 08:00–23:00).
    fn inside_instant() -> String {
        let zone = crate::window::local_zone();
        let date = jiff::civil::date(2026, 12, 9);
        let local = date
            .at(16, 0, 0, 0)
            .to_zoned_datetime(zone)
            .expect("16:00 exists on 2026-12-09 in every zone this test runs in");
        local.timestamp().as_millisecond().to_string()
    }

    fn env_at(instant: String) -> impl Fn(&str) -> Option<String> {
        move |name: &str| (name == "XPST_NOW_MS").then(|| instant.clone())
    }

    /// The gate's `resume_after` is the shipped `next_posting_time().isoformat()`
    /// — a LOCAL datetime, so the sentence carries the machine's own offset.
    ///
    /// The Rust engine rendered it in UTC (`2026-12-09T15:00:00+00:00` where the
    /// shipped engine says `2026-12-09T08:00:00-07:00`). No row could see it
    /// while every batch row ran under the pinned `TZ=UTC`, where the two
    /// renderings are the same string.
    #[test]
    fn the_gate_names_the_resume_instant_in_the_machines_own_zone() {
        let zone = crate::window::local_zone();
        let refusal = batch_window_refusal(&env_at(outside_instant()), &["youtube".to_owned()])
            .expect("the window is closed at 02:00 local");
        let LiveOutcome::Published { report, .. } = &refusal else {
            panic!("a gate refusal is a published outcome carrying failed rows");
        };
        let entry = report.entries().first().expect("one row per destination");
        let Some(xpst_pipeline::outcome::DestinationOutcome::Failed(failed)) = &entry.outcome
        else {
            panic!("the gate's row is a failure");
        };
        let resume = failed
            .metadata
            .get("resume_after")
            .and_then(Value::as_str)
            .expect("the row carries the resume instant");
        // The instant is the next 08:00 in the LOCAL zone, rendered with that
        // zone's own offset — never a UTC rendering of the same instant.
        let parsed: jiff::Timestamp = resume.parse().expect("an ISO instant");
        let local = parsed.to_zoned_datetime(zone.clone());
        assert_eq!(local.hour(), 8, "the resume instant is the window opening");
        assert_eq!(local.minute(), 0);
        assert!(
            resume.ends_with(&local.strftime("%:z").to_string()),
            "`{resume}` does not carry the local offset {}",
            local.strftime("%:z")
        );
        // The defect this pins: the same instant rendered in UTC. Under a zone
        // whose offset is not zero the two strings differ, which is exactly what
        // the `TZ=UTC` batch rows could not see.
        let utc = parsed
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%dT%H:%M:%S%:z")
            .to_string();
        // A zero-offset zone renders the same string either way, so the
        // comparison only means something where the offset is not zero. (The
        // runner's zone is `Etc/UTC`, whose IANA name is not the literal "UTC",
        // so asking the NAME skipped the assertion on exactly the runner this
        // test has to hold.)
        if local.offset().seconds() != 0 {
            assert_ne!(resume, utc, "the resume instant was rendered in UTC");
        }
        assert_eq!(
            failed.metadata.get("deferred").and_then(Value::as_bool),
            Some(true)
        );
    }

    /// The gate answers before any provider call, so the shipped `attempted()`
    /// drops the row and the batch verdict reads it as a non-attempt.
    #[test]
    fn a_gate_refusal_is_not_an_attempt() {
        let refusal = batch_window_refusal(&env_at(outside_instant()), &["youtube".to_owned()])
            .expect("the window is closed");
        let result = crate::batch::result_from_live("111", &refusal);
        assert_eq!(result.rows.len(), 1);
        assert!(
            result.rows[0].deferred,
            "the row carries the deferred marker"
        );
        assert!(
            result.attempts().is_empty(),
            "a deferred row is not an attempt (the shipped `attempted()`)"
        );
        assert_eq!(
            crate::batch::post_exit_code(&result, None),
            crate::batch::EXIT_SUCCESS,
            "an all-deferred batch exits 0, as the shipped `run`/`backfill` do"
        );
    }

    /// Inside the window the gate says nothing at all.
    #[test]
    fn an_open_window_has_no_refusal() {
        let refusal = batch_window_refusal(&env_at(inside_instant()), &["youtube".to_owned()]);
        assert!(refusal.is_none());
    }

    /// The gate's `resume_after` is NAIVE in production and AWARE under a pinned
    /// clock, because `anti_bot._get_local_time` returns `datetime.now()` when
    /// `XPST_NOW_MS` is unset and `pinned.astimezone()` when it is.
    ///
    /// Rendering the offset unconditionally made the Rust document a different
    /// one from the shipped engine's for the same instant, and no row could see
    /// it: every batch row pins the clock, which is exactly the condition that
    /// makes Python's value aware.
    #[test]
    fn the_resume_instant_is_naive_unless_the_clock_is_pinned() {
        let targets = ["youtube".to_owned()];
        // Pinned: the offset is part of the document.
        let pinned = batch_window_refusal(&env_at(outside_instant()), &targets)
            .expect("the window is closed at 02:00 local");
        let pinned_resume = resume_of(&pinned);
        assert!(
            pinned_resume.contains('+') || pinned_resume[10..].contains('-'),
            "a pinned clock renders the local offset: `{pinned_resume}`"
        );
        // Unpinned: `datetime.now()` is naive, so `.isoformat()` carries none.
        let unpinned = batch_window_refusal(&|_: &str| None, &targets);
        let Some(unpinned) = unpinned else {
            // The real clock is inside the window on this runner; the branch is
            // still pinned by the unit test below, which does not need a clock.
            return;
        };
        let unpinned_resume = resume_of(&unpinned);
        assert!(
            !unpinned_resume.contains('+') && !unpinned_resume[10..].contains('-'),
            "an unpinned clock renders a NAIVE local datetime: `{unpinned_resume}`"
        );
        assert_eq!(
            unpinned_resume.len(),
            "2026-12-11T08:00:00".len(),
            "`{unpinned_resume}` is `datetime.isoformat()` with no offset"
        );
    }

    /// The two renderings of one instant, without needing a clock at all.
    #[test]
    fn the_resume_renderer_follows_the_clock_pin() {
        let zone = crate::window::local_zone();
        let opening = jiff::civil::date(2026, 12, 11)
            .at(8, 0, 0, 0)
            .to_zoned_datetime(zone.clone())
            .expect("08:00 exists");
        let naive = crate::window::resume_after_isoformat(&opening, false);
        let aware = crate::window::resume_after_isoformat(&opening, true);
        assert_eq!(naive, "2026-12-11T08:00:00");
        assert!(
            aware.starts_with("2026-12-11T08:00:00"),
            "`{aware}` keeps the wall clock"
        );
        assert_eq!(
            aware.len(),
            "2026-12-11T08:00:00".len() + 6,
            "`{aware}` carries `±HH:MM`"
        );
        // A zero-offset zone renders the same wall clock either way; the offset
        // is the only difference.
        assert_eq!(&aware[..19], &naive[..19]);
    }

    /// The gate's `metadata.resume_after` as a string.
    fn resume_of(outcome: &LiveOutcome) -> String {
        let LiveOutcome::Published { report, .. } = outcome else {
            panic!("a gate refusal is a published outcome carrying failed rows");
        };
        let entry = report.entries().first().expect("one row per destination");
        let Some(xpst_pipeline::outcome::DestinationOutcome::Failed(failed)) = &entry.outcome
        else {
            panic!("the gate's row is a failure");
        };
        failed
            .metadata
            .get("resume_after")
            .and_then(Value::as_str)
            .expect("the row carries the resume instant")
            .to_owned()
    }

    /// `datetime.fromisoformat` + `to_utc`: an offset-bearing string is an
    /// instant, a naive one is LOCAL wall clock.
    ///
    /// `ScheduleManager.requeue` runs the gate's string through exactly that
    /// pair, so a naive `2026-12-11T08:00:00` must land on 08:00 in the machine's
    /// zone — not 08:00 UTC, which is a different instant everywhere else.
    #[test]
    fn a_naive_resume_instant_is_local_wall_clock() {
        let zone = crate::window::local_zone();
        let naive = parse_resume_instant("2026-12-11T08:00:00").expect("a naive stamp");
        let local = naive.to_zoned_datetime(zone.clone());
        assert_eq!(local.hour(), 8);
        assert_eq!(local.minute(), 0);
        // The aware form of the same wall clock is the same instant.
        let aware = parse_resume_instant(&crate::window::resume_after_isoformat(&local, true))
            .expect("an aware stamp");
        assert_eq!(aware, naive);
        // …and an explicit UTC stamp is NOT reinterpreted as local: the same
        // wall clock in UTC is `offset` seconds EARLIER as an instant.
        let utc = parse_resume_instant("2026-12-11T08:00:00+00:00").expect("a UTC stamp");
        assert_eq!(
            utc.as_millisecond(),
            naive.as_millisecond() + i64::from(local.offset().seconds()) * 1000
        );
    }
}
