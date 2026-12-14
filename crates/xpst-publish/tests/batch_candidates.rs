//! The batch commands' publish half, proven against a scripted source.
//!
//! Every test here drives the REAL composition root (`publish_live_with`) with
//! the REAL adapter factory, against a scratch profile whose only source is a
//! scripted `yt-dlp` child process and whose only destination has no credential.
//! Nothing opens a socket and nothing posts to a real account.
//!
//! The four defects these tests exist for (each fails on the tree before the
//! review round):
//!
//! 1. **`run` published the item URL.** A yt-dlp listing carries no media path,
//!    so a batch command that did not download handed the composition root an
//!    `https://…` string and every destination refused it with
//!    `REMOTE_MEDIA_UNSUPPORTED` — while `downloads/` stayed empty.
//! 2. **`filter_new` asked state under `tiktok:111`.** The shipped engine keys
//!    `posted_videos` by the RAW source id, so every candidate looked new and
//!    `run`/`watch` re-published forever.
//! 3. **`watch` never published.** The loop fetched, filtered, downloaded and
//!    slept; it never called the composition root.
//! 4. **A failed attempt wrote no `state.json`.** The credential-failure branch
//!    returned before the sink, so `failures retry` answered `VIDEO_NOT_FOUND`
//!    for a failure the engine had just reported.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use xpst_publish::candidates::{publish_candidate, BatchContext, CandidateRun};
use xpst_publish::live::LiveOutcome;
use xpst_source::service::{SourceService, VideoMetadata};
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

/// 2026-12-04T16:00:00Z — 09:00 in America/Denver, INSIDE the 8–23 window.
const INSIDE_WINDOW_MS: i64 = 1_796_400_000_000;

/// A scripted `yt-dlp`: `--dump-json` lists one entry, a download writes the
/// file `-o` names. The source half is a child process in both engines, so this
/// is what makes the whole path reachable with no network.
const YTDLP_STUB: &str = "#!/bin/sh\n\
for arg in \"$@\"; do\n\
  if [ \"$arg\" = \"--dump-json\" ]; then LIST=1; fi\n\
done\n\
if [ -n \"$LIST\" ]; then\n\
  echo '{\"id\":\"111\",\"description\":\"first clip\",\"duration\":12.5,\"uploader\":\"someone\",\"url\":\"https://www.tiktok.com/@someone/video/111\"}'\n\
  exit 0\n\
fi\n\
prev=\"\"\n\
for arg in \"$@\"; do\n\
  if [ \"$prev\" = \"-o\" ]; then OUT=\"$arg\"; fi\n\
  prev=\"$arg\"\n\
done\n\
if [ -n \"$OUT\" ]; then\n\
  i=0\n\
  while [ $i -lt 2048 ]; do printf x; i=$((i+1)); done > \"$OUT\"\n\
  exit 0\n\
fi\n\
exit 0\n";

/// The ffprobe the planner reads: a compliant 1080x1920 h264 file.
const FFPROBE_STUB: &str = "#!/bin/sh\n\
cat <<'JSON'\n\
{\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"pix_fmt\":\"yuv420p\",\"width\":1080,\"height\":1920,\"avg_frame_rate\":\"30/1\",\"r_frame_rate\":\"30/1\",\"bit_rate\":\"2000000\",\"disposition\":{\"attached_pic\":0}},{\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"sample_rate\":\"44100\"}],\"format\":{\"duration\":\"12.5\",\"bit_rate\":\"2100000\",\"format_name\":\"mov,mp4,m4a,3gp,3g2,mj2\"}}\n\
JSON\n";

/// A scratch profile: one connected destination (YouTube, no credential) and a
/// scripted TikTok source.
fn profile(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("batch-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).expect("create profile");
    std::fs::create_dir_all(dir.join("downloads")).expect("downloads");
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "version: 4\n\
             video:\n  download_dir: {}/downloads\n\
             accounts:\n  youtube:\n    enabled: true\n    video_mode: shorts\n\
             \x20   token_file: {}/credentials/youtube_token.json\n\
             \x20 x:\n    enabled: false\n  instagram:\n    enabled: false\n\
             \x20 tiktok:\n    enabled: false\n    username: someone\n",
            dir.display(),
            dir.display()
        ),
    )
    .expect("seed config");
    for (name, body) in [("yt-dlp", YTDLP_STUB), ("ffprobe", FFPROBE_STUB)] {
        let path = dir.join("bin").join(name);
        std::fs::write(&path, body).expect("seed helper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod helper");
        }
    }
    dir
}

fn view(dir: &Path) -> ConfigView {
    let document = xpst_config::ConfigDocument::read(&dir.join("config.yaml"))
        .expect("read config")
        .raw()
        .clone();
    let env = |_: &str| None;
    ConfigView::load(&document, dir, &env).expect("config view")
}

/// The environment the source service and the composition root read.
fn environment(dir: &Path) -> impl Fn(&str) -> Option<String> {
    let ytdlp = dir.join("bin").join("yt-dlp").display().to_string();
    let ffprobe = dir.join("bin").join("ffprobe").display().to_string();
    move |name: &str| match name {
        "XPST_YTDLP_PATH" => Some(ytdlp.clone()),
        "XPST_FFPROBE_PATH" => Some(ffprobe.clone()),
        "XPST_NOW_MS" => Some(INSIDE_WINDOW_MS.to_string()),
        _ => None,
    }
}

/// The source service bound to the profile's scripted `yt-dlp`.
///
/// `SourceService::new` resolves the binary from the REAL process environment
/// (`XPST_YTDLP_PATH`, then `PATH`), and a test cannot set it — the workspace
/// forbids `unsafe`, so `std::env::set_var` is a compile error. Without this
/// seam the test would run whatever `yt-dlp` the host has (and fail on a
/// machine that has one, pass on a machine that does not). `with_binary` is the
/// injection point the service already exposes.
fn scripted(config: &ConfigView, dir: &Path) -> SourceService {
    SourceService::with_binary(
        config.clone(),
        dir,
        Some(dir.join("bin").join("yt-dlp").display().to_string()),
    )
}

/// Serializes the tests that pin `XPST_FFPROBE_PATH`.
///
/// `xpst_media::probe` reads the process environment, so two tests that pin it
/// concurrently would see each other's value. The mutex makes the pin a
/// critical section; the guard restores the previous value on drop.
static PROBE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct ProbeGuard {
    previous: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl ProbeGuard {
    fn pin(dir: &Path) -> Self {
        let lock = PROBE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous = std::env::var_os("XPST_FFPROBE_PATH");
        std::env::set_var("XPST_FFPROBE_PATH", dir.join("bin").join("ffprobe"));
        Self {
            previous,
            _lock: lock,
        }
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var("XPST_FFPROBE_PATH", value),
            None => std::env::remove_var("XPST_FFPROBE_PATH"),
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

fn describe(run: &CandidateRun) -> String {
    match (&run.download_error, &run.outcome) {
        (Some(error), _) => format!("download failed: {error}"),
        (None, Some(LiveOutcome::Published { status, .. })) => format!("published: {status}"),
        (None, Some(other)) => format!("outcome: {}", xpst_publish::report::live_cli(other, 0)),
        (None, None) => "no outcome".to_string(),
    }
}

/// 1. The candidate is DOWNLOADED, and the publish records under the SOURCE id.
///
/// The defect: `request_for` fell back to `video.url`, so the composition root
/// was handed an `https://…` string and every destination refused it with
/// `REMOTE_MEDIA_UNSUPPORTED` while `downloads/` stayed empty.
#[test]
fn a_candidate_is_downloaded_before_it_is_published() {
    let dir = profile("download");
    let config = view(&dir);
    let env = environment(&dir);
    let host = Host::new(&config, &dir, &env);
    let service = scripted(&config, &dir);
    let videos = match service.fetch("tiktok", 5) {
        xpst_source::service::FetchOutcome::Fetched(videos) => videos,
        other => panic!("the scripted source must answer: {other:?}"),
    };
    assert_eq!(videos.len(), 1, "one scripted entry");
    // The planner and the YouTube adapter resolve `ffprobe` from the REAL
    // environment (`XPST_FFPROBE_PATH`, then `PATH`, then `<config dir>/bin`),
    // so the publish runs with the profile's stub pinned — serialized against
    // the other test in this binary that does the same.
    let _probe = ProbeGuard::pin(&dir);
    assert!(
        videos[0].media_paths.is_empty(),
        "a yt-dlp listing carries no media path — that is why the download matters"
    );

    let runtime = runtime();
    let batch = BatchContext {
        runtime: Some(&runtime),
        view: &config,
        config_dir: &dir,
        env: &env,
        host: &host,
        owner: "batch-test",
        shape: xpst_publish::compose::PlanShape::CLI,
    };
    let run = publish_candidate(
        &batch,
        &service,
        &videos[0],
        &["youtube".to_string()],
        &dir.join("downloads"),
    );

    // The download landed, and the media path handed to the composition root is
    // the local file — never the item URL.
    let media = run.media_path.clone().expect("a downloaded file");
    assert!(
        Path::new(&media).exists(),
        "the download must exist on disk: {media}"
    );
    assert!(
        dir.join("downloads").join("111.mp4").exists(),
        "the source wrote downloads/111.mp4"
    );
    assert!(
        !media.starts_with("http"),
        "the composition root must be handed a local path, not the item URL: {media}"
    );

    // The publish ran and failed on the destination's own credential — the
    // uploader's sentence, not a `REMOTE_MEDIA_UNSUPPORTED` refusal.
    let outcome = run.outcome.as_ref().expect("an outcome");
    let document = xpst_publish::report::live_cli(outcome, 1);
    let error = document["platforms"]["youtube"]["error"]
        .as_str()
        .unwrap_or_default();
    assert!(
        error.contains("YOUTUBE_UPLOAD_ERROR"),
        "the uploader's own sentence: {error} ({})",
        describe(&run)
    );
    assert!(
        !error.contains("REMOTE_MEDIA_UNSUPPORTED"),
        "the media was local, so the remote-media refusal must not fire: {error}"
    );

    // The record is keyed by the SOURCE's id — what `filter_new` asks about.
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("state.json"))
            .expect("state.json is JSON");
    assert!(
        state["posted_videos"].get("111").is_some(),
        "the record is keyed by the raw source id: {state}"
    );
    assert!(
        state["posted_videos"].get("tiktok:111").is_none(),
        "not by the composite id: {state}"
    );
}

/// 2. A record already posted under the raw id makes the candidate NOT new.
///
/// The defect: `filter_new` asked under `tiktok:111`, found nothing, and every
/// candidate looked new on every cycle.
#[test]
fn a_video_posted_under_the_raw_id_is_not_new() {
    let dir = profile("filter");
    let config = view(&dir);
    let service = scripted(&config, &dir);
    let videos = match service.fetch("tiktok", 5) {
        xpst_source::service::FetchOutcome::Fetched(videos) => videos,
        other => panic!("the scripted source must answer: {other:?}"),
    };
    let state = json!({
        "posted_videos": {
            "111": {"posted_to": {"youtube": {"id": "yt-1"}}},
        }
    });
    let kept = SourceService::filter_new(videos.clone(), &state, &["youtube".to_string()]);
    assert!(kept.is_empty(), "a fully posted video is not new: {kept:?}");

    // …and the composite key is NOT what the shipped engine writes, so a state
    // keyed that way must not suppress the candidate (it would be a different
    // bug: a video that never posts).
    let composite = json!({
        "posted_videos": {
            "tiktok:111": {"posted_to": {"youtube": {"id": "yt-1"}}},
        }
    });
    let kept = SourceService::filter_new(videos, &composite, &["youtube".to_string()]);
    assert_eq!(kept.len(), 1, "the composite key is not the record key");
}

/// 3. A failed attempt is RECORDED, so `failures retry` can find it.
///
/// The defect: the credential-failure branch returned before the sink, so a run
/// that failed every destination left no `state.json` at all.
#[test]
fn a_failed_attempt_is_recorded_in_state_json() {
    let dir = profile("failure");
    let config = view(&dir);
    let env = environment(&dir);
    let host = Host::new(&config, &dir, &env);
    let service = scripted(&config, &dir);
    let videos = match service.fetch("tiktok", 5) {
        xpst_source::service::FetchOutcome::Fetched(videos) => videos,
        other => panic!("the scripted source must answer: {other:?}"),
    };
    // The planner and the YouTube adapter resolve `ffprobe` from the REAL
    // environment (`XPST_FFPROBE_PATH`, then `PATH`, then `<config dir>/bin`),
    // so the publish runs with the profile's stub pinned — serialized against
    // the other test in this binary that does the same. Without the pin this
    // test only passed when a sibling test happened to hold the pin: the
    // planner then refused the media on the HOST's ffprobe (or on none), the
    // credential-failure branch was never reached, and no record was written.
    let _probe = ProbeGuard::pin(&dir);
    let runtime = runtime();
    let batch = BatchContext {
        runtime: Some(&runtime),
        view: &config,
        config_dir: &dir,
        env: &env,
        host: &host,
        owner: "batch-test",
        shape: xpst_publish::compose::PlanShape::CLI,
    };
    let run = publish_candidate(
        &batch,
        &service,
        &videos[0],
        &["youtube".to_string()],
        &dir.join("downloads"),
    );
    assert!(run.outcome.is_some(), "{}", describe(&run));

    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("state.json"))
            .expect("a failed attempt must write state.json"),
    )
    .expect("state.json is JSON");
    let record = &state["posted_videos"]["111"];
    assert!(
        record.is_object(),
        "the record exists under the source id: {state}"
    );
    assert_eq!(
        record["posted_to"].as_object().map(serde_json::Map::len),
        Some(0),
        "a failed attempt records no destination id: {record}"
    );
    let error = record["errors"]["youtube"]["error"]
        .as_str()
        .unwrap_or_default();
    assert!(
        error.contains("YOUTUBE_UPLOAD_ERROR"),
        "the failure carries the uploader's own sentence: {record}"
    );

    // The retry plan now resolves — the whole point of the record. The planner
    // takes the RAW record, exactly as the shipped `StateManager.get_video`
    // hands it over.
    let plan = xpst_publish::batch::plan_failure_retry(
        Some(record),
        &dir.join("downloads"),
        "111",
        "youtube",
    );
    assert!(
        plan.ok(),
        "the recorded failure is retryable: {:?} {:?}",
        plan.error_code,
        plan.error_message
    );
}

/// 4. A source that cannot fetch is a per-candidate failure, never a silent
///    skip: the download error is carried and the batch rule counts it.
#[test]
fn a_download_failure_is_a_per_candidate_failure() {
    let dir = profile("download-failure");
    // A source whose download writes nothing: the listing still answers, so the
    // candidate exists and the DOWNLOAD is what fails.
    std::fs::write(
        dir.join("bin").join("yt-dlp"),
        "#!/bin/sh\n\
for arg in \"$@\"; do\n\
  if [ \"$arg\" = \"--dump-json\" ]; then\n\
    echo '{\"id\":\"111\",\"description\":\"first clip\",\"duration\":12.5,\"uploader\":\"someone\"}'\n\
    exit 0\n\
  fi\n\
done\n\
echo 'ERROR: unable to download' >&2\n\
exit 1\n",
    )
    .expect("seed failing downloader");
    // The download directory starts EMPTY: a file left by an earlier run would
    // be reused as `cached` and the failure would never be reached.
    let _ = std::fs::remove_dir_all(dir.join("downloads"));
    std::fs::create_dir_all(dir.join("downloads")).expect("downloads");
    let config = view(&dir);
    let env = environment(&dir);
    let host = Host::new(&config, &dir, &env);
    // The binary is injected rather than resolved from the process environment:
    // `resolve_binary()` reads `XPST_YTDLP_PATH` from the REAL environment, and
    // a test cannot set it (the workspace forbids `unsafe`, so `set_var` is a
    // compile error) — so a `SourceService::new` here would run whatever
    // `yt-dlp` the host has. `with_binary` is the seam.
    let service = SourceService::with_binary(
        config.clone(),
        &dir,
        Some(dir.join("bin").join("yt-dlp").display().to_string()),
    );
    let videos = match service.fetch("tiktok", 5) {
        xpst_source::service::FetchOutcome::Fetched(videos) => videos,
        other => panic!("the listing must answer: {other:?}"),
    };
    // The listing itself must not have written anything, and the directory is
    // emptied again immediately before the publish so a stale file from an
    // earlier run cannot be reused as `cached`.
    let _ = std::fs::remove_dir_all(dir.join("downloads"));
    std::fs::create_dir_all(dir.join("downloads")).expect("downloads");
    let runtime = runtime();
    let batch = BatchContext {
        runtime: Some(&runtime),
        view: &config,
        config_dir: &dir,
        env: &env,
        host: &host,
        owner: "batch-test",
        shape: xpst_publish::compose::PlanShape::CLI,
    };
    let run = publish_candidate(
        &batch,
        &service,
        &videos[0],
        &["youtube".to_string()],
        &dir.join("downloads"),
    );
    assert!(
        run.download_failed(),
        "the download failure is carried: {}",
        describe(&run)
    );
    assert!(run.outcome.is_none(), "nothing was published");
    let failure = xpst_publish::candidates::download_failure(&run).expect("a failure document");
    assert_eq!(failure["video_id"], json!("111"));
    assert!(
        failure["error"]
            .as_str()
            .unwrap_or_default()
            .contains("ERROR"),
        "the source's own sentence: {failure}"
    );

    // The batch rule reads a candidate that never reached a provider as "no
    // destination was attempted" — exit 10, never a silent success.
    let row = xpst_publish::candidates::batch_result(&run);
    let outcome = xpst_publish::batch::batch_outcome(&[row]);
    assert_eq!(outcome["exit_code"], json!(10), "{outcome}");
}

/// 5. The record id is the caller's when it has one, and the manual-post rule
///    otherwise — so `post` and `xpst_post` keep keying on the file.
#[test]
fn the_record_id_is_the_callers_when_it_has_one() {
    let video = VideoMetadata {
        video_id: "111".to_string(),
        url: "https://www.tiktok.com/@someone/video/111".to_string(),
        caption: "first clip".to_string(),
        description: String::new(),
        duration: 12.5,
        content_type: "video".to_string(),
        source_platform: "tiktok".to_string(),
        author: "someone".to_string(),
        media_paths: Vec::new(),
        timestamp: String::new(),
        extra: Value::Null,
    };
    let request =
        xpst_publish::candidates::request_for(&video, "/tmp/111.mp4", &["youtube".to_string()]);
    assert_eq!(request.record_id.as_deref(), Some("111"));
    assert_eq!(request.media_paths, vec!["/tmp/111.mp4".to_string()]);

    let manual =
        xpst_publish::request::PostRequest::from_cli(xpst_publish::request::CliArguments {
            video: vec!["/tmp/clip.mp4".to_string()],
            caption: Some("hello".to_string()),
            ..xpst_publish::request::CliArguments::default()
        })
        .expect("a valid manual post");
    assert_eq!(
        manual.record_id, None,
        "a manual post keys on the file, not on a source id"
    );
}

/// 6. A TEXT post that fails records NOTHING, and still materialises the
///    document.
///
/// The shipped `upload_text_to_platform` writes no `mark_video_failed` and no
/// `update_platform_health` on failure — only the circuit breaker and a
/// notification — while `CrossPostEngine.post_text` ends with
/// `self.state.save()`. So the document exists, `posted_videos` is empty, and
/// the platform table is untouched. The Rust engine wrote a dead-letter record
/// (and bumped `health.platforms.x` three times) for a text post, which is a
/// document the shipped engine never produces and which nothing could clear:
/// `failures retry` resolves a target from a local media file, and a text post
/// has none.
#[test]
fn a_failed_text_post_records_no_dead_letter_and_still_writes_the_document() {
    let dir = profile("text-failure");
    // X is the only enabled destination and there is no cookie jar.
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "version: 4\n\
             video:\n  download_dir: {}/downloads\n\
             accounts:\n  youtube:\n    enabled: false\n\
             \x20 x:\n    enabled: true\n  instagram:\n    enabled: false\n\
             \x20 tiktok:\n    enabled: false\n",
            dir.display()
        ),
    )
    .expect("seed config");
    let config = view(&dir);
    let env = environment(&dir);
    let host = Host::new(&config, &dir, &env);
    let request =
        xpst_publish::request::PostRequest::from_cli(xpst_publish::request::CliArguments {
            text: Some("hello from the queue".to_string()),
            platforms: Some("x".to_string()),
            ..xpst_publish::request::CliArguments::default()
        })
        .expect("a valid text post");
    let runtime = runtime();
    let adapters = |platform: &str| xpst_publish::live::build_live_adapter(&config, &dir, platform);
    let account = |_: &str| "default".to_string();
    let context = xpst_publish::live::LiveContext {
        host: &host,
        config_dir: &dir,
        env: &env,
        now_ms: INSIDE_WINDOW_MS,
        now: xpst_publish::now(&env).to_zoned_datetime(xpst_publish::window::local_zone()),
        account: &account,
        owner: "batch-test",
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters: &adapters,
        defer_outside_window: true,
    };
    let outcome = runtime.block_on(xpst_publish::live::publish_live_with(&context, &request));
    let LiveOutcome::Published { report, .. } = &outcome else {
        panic!(
            "the text post must reach the publish path: {}",
            describe_outcome(&outcome)
        );
    };
    let row = report.entry("x").expect("one destination row");
    let sentence = match &row.outcome {
        Some(xpst_pipeline::outcome::DestinationOutcome::Failed(failed)) => failed.detail.clone(),
        other => panic!("the destination must fail: {other:?}"),
    };
    assert!(
        sentence.starts_with("X_POST_TEXT_ERROR: X cookies not found"),
        "the TEXT path's own sentence, not the media path's: {sentence}"
    );

    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("state.json"))
            .expect("the shipped post_text still saves the document"),
    )
    .expect("state.json is JSON");
    assert_eq!(
        state["posted_videos"],
        json!({}),
        "a failed TEXT post records no dead-letter entry: {state}"
    );
    assert_eq!(
        state["health"]["platforms"]["x"]["failures"],
        json!(0),
        "a failed TEXT post does not bump the platform's failure count: {state}"
    );
}

fn describe_outcome(outcome: &LiveOutcome) -> String {
    match outcome {
        LiveOutcome::Published { status, .. } => format!("published: {status}"),
        other => format!("{}", xpst_publish::report::live_cli(other, 0)),
    }
}
