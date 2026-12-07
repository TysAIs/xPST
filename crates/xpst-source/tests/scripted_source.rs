//! The source half against a scripted source: no network, no yt-dlp install.
//!
//! Every test here points `XPST_YTDLP_PATH` at a shell script that prints the
//! lines a real yt-dlp would print (or fails the way one does), so the command
//! line, the parser and the failure classification are exercised for real —
//! a child process is spawned, its stdout is parsed, and its exit status is
//! judged. Nothing here opens a socket.

use std::path::{Path, PathBuf};

use xpst_source::service::{FetchOutcome, SourceService};
use xpst_source::ytdlp::{YtDlpSource, YtDlpSpec};

/// Serialises the tests that spawn a scripted binary.
///
/// `ETXTBSY` ("Text file busy") is a FORK/WRITE race, not a per-file one: a
/// thread that `fork`s while ANY thread has a file open for writing can make
/// the child's `exec` fail, and `cargo test` runs these cases in parallel. The
/// write-then-rename in [`script`] narrows the window but cannot close it, so
/// the spawning tests take this lock. It is a test-only cost (each case runs in
/// milliseconds) and it makes the suite deterministic.
static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Write an executable script and return its path.
///
/// The body is written to a temporary name and RENAMED into place, because a
/// script that is still open for writing when another thread `fork`s makes the
/// child's `exec` fail with `ETXTBSY` ("Text file busy"). Measured: this test
/// binary runs its cases in parallel, and `a_non_zero_exit_with_entries_is_a_
/// warning_not_a_failure` failed once under `cargo test --workspace` with
/// exactly that error while passing in isolation. Renaming means the path that
/// is executed was never open for writing.
fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let staging = dir.join(format!(".{name}.staging"));
    std::fs::write(&staging, body).expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&staging).expect("stat").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&staging, permissions).expect("chmod");
    }
    std::fs::rename(&staging, &path).expect("publish script");
    path
}

fn scratch(name: &str) -> PathBuf {
    // The name carries the test's own name AND the pid, and the directory is
    // removed first: two tests in this binary run in parallel, and a shared
    // `xpst-source-<pid>` base would let one test's `remove_dir_all` delete the
    // other's script mid-run (measured: `a_scripted_source_lists_its_entries`
    // failed once under `cargo test --workspace` and passed in isolation).
    let dir = std::env::temp_dir().join(format!("xpst-source-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn a_scripted_source_lists_its_entries() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("list");
    let binary = script(
        &dir,
        "yt-dlp",
        "#!/bin/sh\nprintf '%s\\n' '{\"id\":\"111\",\"description\":\"first clip\"}'\n\
         printf '%s\\n' '{\"id\":\"222\",\"description\":\"second clip\"}'\n",
    );
    let source = YtDlpSource::new(
        YtDlpSpec::tiktok("someone", None, false),
        binary.display().to_string(),
    );
    let videos = source.list_videos(5).expect("listing");
    assert_eq!(videos.len(), 2);
    assert_eq!(videos[0].video_id, "111");
    assert_eq!(videos[0].caption, "first clip");
    assert_eq!(videos[0].source_platform, "tiktok");
    assert_eq!(videos[1].composite_id(), "tiktok:222");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_source_that_cannot_fetch_is_a_failure_not_an_empty_list() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("fail");
    let binary = script(
        &dir,
        "yt-dlp",
        "#!/bin/sh\necho 'ERROR: Unable to extract video data' >&2\nexit 1\n",
    );
    let source = YtDlpSource::new(
        YtDlpSpec::tiktok("someone", None, false),
        binary.display().to_string(),
    );
    let error = source.list_videos(5).expect_err("a dead source must fail");
    assert!(
        error.starts_with("Failed to fetch videos: "),
        "the shipped sentence, got {error}"
    );
    assert!(error.contains("Unable to extract video data"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_non_zero_exit_with_entries_is_a_warning_not_a_failure() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("warn");
    let binary = script(
        &dir,
        "yt-dlp",
        "#!/bin/sh\nprintf '%s\\n' '{\"id\":\"333\",\"description\":\"still here\"}'\n\
         echo 'WARNING: some extractor noise' >&2\nexit 1\n",
    );
    let source = YtDlpSource::new(
        YtDlpSpec::tiktok("someone", None, false),
        binary.display().to_string(),
    );
    let videos = source
        .list_videos(5)
        .expect("entries win over the exit code");
    assert_eq!(videos.len(), 1);
    assert_eq!(videos[0].video_id, "333");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_service_records_a_fetch_failure_in_health_sources() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("health");
    let binary = script(&dir, "yt-dlp", "#!/bin/sh\necho 'boom' >&2\nexit 1\n");
    let config_dir = dir.join("profile");
    std::fs::create_dir_all(&config_dir).expect("profile");
    let document =
        xpst_config::yaml::from_str("accounts:\n  tiktok:\n    username: someone\n").expect("yaml");
    let env = |name: &str| std::env::var(name).ok();
    let view = xpst_surface::config_view::ConfigView::load(&document, &config_dir, &env)
        .expect("config view");
    let service = SourceService::with_binary(view, &config_dir, Some(binary.display().to_string()));

    let outcome = service.fetch("tiktok", 5);
    match &outcome {
        FetchOutcome::Failed { source, error } => {
            assert_eq!(source, "tiktok");
            assert!(error.contains("boom"));
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    assert!(!outcome.answered());

    let state = xpst_state::status::effective_state(&config_dir);
    let entry = state
        .get("health")
        .and_then(|health| health.get("sources"))
        .and_then(|sources| sources.get("tiktok"))
        .expect("health.sources.tiktok");
    assert_eq!(entry.get("status").and_then(|v| v.as_str()), Some("error"));
    assert_eq!(
        entry.get("consecutive_failures").and_then(|v| v.as_u64()),
        Some(1)
    );
    assert!(entry
        .get("last_error")
        .and_then(|v| v.as_str())
        .is_some_and(|text| text.contains("boom")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unconfigured_source_is_not_a_failure() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("unconfigured");
    let config_dir = dir.join("profile");
    std::fs::create_dir_all(&config_dir).expect("profile");
    let document =
        xpst_config::yaml::from_str("accounts:\n  tiktok:\n    username: ''\n").expect("yaml");
    let env = |name: &str| std::env::var(name).ok();
    let view = xpst_surface::config_view::ConfigView::load(&document, &config_dir, &env)
        .expect("config view");
    let service = SourceService::with_binary(view, &config_dir, None);
    match service.fetch("tiktok", 5) {
        FetchOutcome::Unconfigured { reason, .. } => {
            assert_eq!(reason, "TikTok username not configured");
        }
        other => panic!("expected unconfigured, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_binary_is_a_named_failure() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("nobinary");
    let config_dir = dir.join("profile");
    std::fs::create_dir_all(&config_dir).expect("profile");
    let document =
        xpst_config::yaml::from_str("accounts:\n  tiktok:\n    username: someone\n").expect("yaml");
    let env = |name: &str| std::env::var(name).ok();
    let view = xpst_surface::config_view::ConfigView::load(&document, &config_dir, &env)
        .expect("config view");
    let service = SourceService::with_binary(view, &config_dir, None);
    match service.fetch("tiktok", 5) {
        FetchOutcome::Failed { error, .. } => {
            assert!(error.contains("yt-dlp not found"), "got {error}");
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_local_source_lists_a_directory_and_groups_a_carousel() {
    let dir = scratch("local");
    let media = dir.join("media");
    std::fs::create_dir_all(&media).expect("media dir");
    std::fs::write(media.join("solo.mp4"), b"x").expect("solo");
    std::fs::write(media.join("post_001.jpg"), b"x").expect("one");
    std::fs::write(media.join("post_002.jpg"), b"x").expect("two");

    let mut source = xpst_source::LocalSource::new();
    source.set_path(&media.display().to_string());
    let videos = source.list_videos(10).expect("listing");
    assert_eq!(videos.len(), 2, "one solo video and one carousel group");
    let carousel = videos
        .iter()
        .find(|video| video.video_id == "post")
        .expect("the grouped carousel");
    assert_eq!(carousel.content_type, "carousel_image");
    assert_eq!(carousel.media_paths.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_local_download_copies_the_file_and_reuses_it() {
    let dir = scratch("localcopy");
    let media = dir.join("media");
    std::fs::create_dir_all(&media).expect("media dir");
    std::fs::write(media.join("clip.mp4"), b"payload").expect("clip");
    let downloads = dir.join("downloads");

    let mut source = xpst_source::LocalSource::new();
    source.set_path(&media.display().to_string());
    let first = source.download("clip", &downloads).expect("first copy");
    assert_eq!(first.format_used, "local");
    assert!(first.video_path.exists());
    let second = source.download("clip", &downloads).expect("second copy");
    assert_eq!(second.format_used, "cached");
    let _ = std::fs::remove_dir_all(&dir);
}
