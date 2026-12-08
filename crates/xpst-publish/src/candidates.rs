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
            }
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
    let adapters =
        |platform: &str| -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
            crate::live::build_live_adapter(context.view, context.config_dir, platform)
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
        adapters: &adapters,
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
