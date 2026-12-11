//! The candidate half against a scripted fetcher: every platform, no network.
//!
//! Two kinds of test live here:
//!
//! 1. **The scripted fetcher** ([`ScriptedFetcher`]) drives TikTok, Instagram,
//!    YouTube and local through [`Source::resolve`] with no process and no
//!    socket at all. That is the CI path: the trait is the seam, so the whole
//!    resolver — including every failure variant — is exercised in memory.
//! 2. **The real fetcher** ([`YtDlpFetcher`]) is pointed at a shell script on
//!    `XPST_YTDLP_PATH`-style injection (the binary is a constructor argument,
//!    so no process environment is mutated). The script prints the JSON a real
//!    yt-dlp prints and writes the file a real yt-dlp writes, so the command
//!    line, the `--print-json` parse and the failure classification are real —
//!    a child process is spawned, its stdout is parsed, its exit status is
//!    judged. Nothing here opens a socket.

use std::path::{Path, PathBuf};

use xpst_source::candidate::{
    Candidate, FetchedMedia, Fetcher, Platform, ScriptedFetcher, Source, SourceError,
};
use xpst_source::service::VideoMetadata;
use xpst_source::ytdlp::YtDlpFetcher;

/// Serialises the tests that spawn a scripted binary.
///
/// `ETXTBSY` is a FORK/WRITE race: a thread that `fork`s while ANY thread has a
/// file open for writing can make the child's `exec` fail, and `cargo test`
/// runs these cases in parallel. The write-then-rename in [`script`] narrows
/// the window but cannot close it, so the spawning tests take this lock.
static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Write an executable script and return its path (write-then-rename, so the
/// executed path was never open for writing).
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
    let dir = std::env::temp_dir().join(format!("xpst-candidate-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn metadata(id: &str, platform: &str, caption: &str) -> VideoMetadata {
    VideoMetadata {
        video_id: id.to_string(),
        url: format!("https://example.invalid/{id}"),
        caption: caption.to_string(),
        description: caption.to_string(),
        duration: 12.5,
        content_type: "video".to_string(),
        source_platform: platform.to_string(),
        author: "someone".to_string(),
        media_paths: Vec::new(),
        timestamp: "20260101".to_string(),
        extra: serde_json::Value::Null,
    }
}

// ---------------------------------------------------------------------------
// The scripted fetcher: every platform, in memory.
// ---------------------------------------------------------------------------

#[test]
fn every_remote_platform_resolves_through_the_scripted_fetcher() {
    let dir = scratch("all-platforms");
    let mut fetcher = ScriptedFetcher::new();
    let mut expected = Vec::new();
    for (platform, id) in [
        (Platform::TikTok, "tt-1"),
        (Platform::Instagram, "ig-1"),
        (Platform::YouTube, "yt-1"),
    ] {
        let file = dir.join(format!("{id}.mp4"));
        std::fs::write(&file, b"payload").expect("write media");
        fetcher.media(
            platform,
            id,
            &file,
            Some(metadata(id, platform.as_str(), "a caption")),
        );
        expected.push((platform, id.to_string(), file));
    }
    assert_eq!(fetcher.len(), 3, "three candidates scripted");

    let source = Source::with_fetcher(&fetcher);
    for (platform, id, file) in expected {
        let resolved = source
            .resolve(&Candidate::remote(platform, &id), &dir)
            .unwrap_or_else(|error| panic!("{platform} {id} must resolve: {error}"));
        assert_eq!(resolved.path, file, "{platform} resolves to its own file");
        assert_eq!(resolved.mime, "video/mp4");
        assert_eq!(resolved.metadata.video_id, id);
        assert_eq!(resolved.metadata.source_platform, platform.as_str());
        assert_eq!(resolved.metadata.caption, "a caption");
        assert_eq!(resolved.metadata.duration, 12.5);
        assert_eq!(resolved.format_used, "scripted");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_local_candidate_needs_no_fetcher_at_all() {
    let dir = scratch("local-no-fetcher");
    let file = dir.join("clip.mov");
    std::fs::write(&file, b"payload").expect("write media");
    let source = Source::new(None);
    let resolved = source
        .resolve(&Candidate::local(file.display().to_string()), &dir)
        .expect("a local candidate resolves without a fetcher");
    assert_eq!(resolved.mime, "video/quicktime");
    assert_eq!(resolved.metadata.video_id, "clip");
    assert_eq!(resolved.metadata.source_platform, "local");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failure_is_per_candidate_and_the_rest_of_the_batch_continues() {
    // The contract the batch commands depend on: one dead candidate is a typed
    // error for THAT candidate, and the caller keeps going.
    let dir = scratch("batch");
    let good = dir.join("good.mp4");
    std::fs::write(&good, b"payload").expect("write media");
    let mut fetcher = ScriptedFetcher::new();
    fetcher.media(Platform::TikTok, "good", &good, None);
    fetcher.failure(Platform::TikTok, "dead", "Unable to extract video data");
    let source = Source::with_fetcher(&fetcher);

    let candidates = [
        Candidate::remote(Platform::TikTok, "dead"),
        Candidate::remote(Platform::TikTok, "good"),
        Candidate::remote(Platform::Instagram, "unscripted"),
    ];
    let mut resolved = Vec::new();
    let mut failures = Vec::new();
    for candidate in &candidates {
        match source.resolve(candidate, &dir) {
            Ok(item) => resolved.push(item),
            Err(error) => failures.push(error),
        }
    }

    assert_eq!(resolved.len(), 1, "the good candidate still resolves");
    assert_eq!(resolved[0].metadata.video_id, "good");
    assert_eq!(
        failures.len(),
        2,
        "two candidates failed, none were skipped"
    );

    // Each failure names its own candidate — that is what makes it reportable.
    assert_eq!(failures[0].platform(), Some(Platform::TikTok));
    assert_eq!(failures[0].id(), Some("dead"));
    assert_eq!(failures[0].code(), "SOURCE_FETCH_FAILED");
    assert!(failures[0]
        .to_string()
        .contains("Unable to extract video data"));

    assert_eq!(failures[1].platform(), Some(Platform::Instagram));
    assert_eq!(failures[1].id(), Some("unscripted"));
    assert_eq!(failures[1].code(), "SOURCE_FETCH_FAILED");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_failure_variant_has_a_distinct_code_and_names_its_candidate() {
    let dir = scratch("codes");
    let mut fetcher = ScriptedFetcher::new();
    fetcher.failure(Platform::YouTube, "dead", "boom");
    fetcher.media(Platform::YouTube, "ghost", dir.join("ghost.mp4"), None);
    let source = Source::with_fetcher(&fetcher);

    let cases: Vec<(SourceError, &str)> = vec![
        (
            source
                .resolve(&Candidate::remote(Platform::YouTube, "dead"), &dir)
                .expect_err("fetch failure"),
            "SOURCE_FETCH_FAILED",
        ),
        (
            source
                .resolve(&Candidate::remote(Platform::YouTube, "ghost"), &dir)
                .expect_err("missing media"),
            "SOURCE_MISSING_MEDIA",
        ),
        (
            Source::new(None)
                .resolve(&Candidate::remote(Platform::TikTok, "1"), &dir)
                .expect_err("no fetcher"),
            "SOURCE_NO_FETCHER",
        ),
        (
            source
                .resolve(
                    &Candidate::local(dir.join("absent.mp4").display().to_string()),
                    &dir,
                )
                .expect_err("local not found"),
            "SOURCE_LOCAL_NOT_FOUND",
        ),
        (
            source
                .resolve(&Candidate::local(dir.display().to_string()), &dir)
                .expect_err("local not media"),
            "SOURCE_LOCAL_NOT_MEDIA",
        ),
        (
            source
                .resolve_named("myspace", "1", &dir)
                .expect_err("unsupported platform"),
            "SOURCE_UNSUPPORTED_PLATFORM",
        ),
    ];

    let mut codes: Vec<&str> = Vec::new();
    for (error, expected) in &cases {
        assert_eq!(error.code(), *expected, "{error}");
        assert!(
            !error.to_string().is_empty(),
            "every error renders a sentence"
        );
        codes.push(error.code());
    }
    codes.sort_unstable();
    codes.dedup();
    assert_eq!(codes.len(), cases.len(), "the codes are distinct");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_candidate_named_by_string_parses_its_platform() {
    let dir = scratch("named");
    let file = dir.join("ig.mp4");
    std::fs::write(&file, b"payload").expect("write media");
    let mut fetcher = ScriptedFetcher::new();
    fetcher.media(Platform::Instagram, "ig", &file, None);
    let source = Source::with_fetcher(&fetcher);
    let resolved = source
        .resolve_named("Instagram", "ig", &dir)
        .expect("a case-insensitive platform name resolves");
    assert_eq!(resolved.metadata.source_platform, "instagram");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// The real fetcher, against a scripted binary.
// ---------------------------------------------------------------------------

#[test]
fn the_real_fetcher_runs_the_shipped_command_line_and_parses_its_json() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("real");
    let downloads = dir.join("downloads");
    // A scripted yt-dlp: it records its argv, writes the output file the `-o`
    // argument names, and prints the item JSON `--print-json` would print.
    let binary = script(
        &dir,
        "yt-dlp",
        "#!/bin/sh\n\
         printf '%s\\n' \"$@\" > \"$(dirname \"$0\")/argv.txt\"\n\
         out=''\n\
         while [ $# -gt 0 ]; do\n\
           if [ \"$1\" = '-o' ]; then out=\"$2\"; fi\n\
           shift\n\
         done\n\
         mkdir -p \"$(dirname \"$out\")\"\n\
         head -c 2048 /dev/zero | tr '\\0' 'x' > \"$out\"\n\
         printf '%s\\n' '{\"id\":\"tt-9\",\"description\":\"from the platform\",\"duration\":7.5,\"uploader\":\"someone\",\"webpage_url\":\"https://www.tiktok.com/@someone/video/tt-9\"}'\n",
    );
    let fetcher = YtDlpFetcher::new(binary.display().to_string());
    let source = Source::with_fetcher(&fetcher);
    let resolved = source
        .resolve(&Candidate::remote(Platform::TikTok, "tt-9"), &downloads)
        .expect("the scripted binary produces a file");

    assert!(resolved.path.exists(), "the file the fetcher named exists");
    assert_eq!(resolved.metadata.video_id, "tt-9");
    assert_eq!(resolved.metadata.caption, "from the platform");
    assert_eq!(resolved.metadata.duration, 7.5);
    assert_eq!(resolved.metadata.author, "someone");
    assert_eq!(resolved.metadata.source_platform, "tiktok");
    assert_eq!(resolved.format_used, "best_no_watermark");
    assert_eq!(resolved.mime, "video/mp4");

    // The command line is the shipped one: the item URL, the format ladder's
    // first rung, `--print-json`, and the output path.
    let argv = std::fs::read_to_string(dir.join("argv.txt")).expect("argv");
    assert!(
        argv.contains("https://www.tiktok.com/@/video/tt-9"),
        "the item URL is built from the id: {argv}"
    );
    assert!(
        argv.contains("--print-json"),
        "metadata comes from the run: {argv}"
    );
    assert!(
        argv.contains("bv*[ext=mp4]+ba[ext=m4a]/bv*+ba/b[ext=mp4]/b"),
        "the first rung of the shipped ladder: {argv}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_real_fetcher_passes_a_url_candidate_through_unchanged() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("real-url");
    let downloads = dir.join("downloads");
    let binary = script(
        &dir,
        "yt-dlp",
        "#!/bin/sh\n\
         printf '%s\\n' \"$@\" > \"$(dirname \"$0\")/argv.txt\"\n\
         out=''\n\
         while [ $# -gt 0 ]; do\n\
           if [ \"$1\" = '-o' ]; then out=\"$2\"; fi\n\
           shift\n\
         done\n\
         mkdir -p \"$(dirname \"$out\")\"\n\
         head -c 2048 /dev/zero | tr '\\0' 'x' > \"$out\"\n",
    );
    let fetcher = YtDlpFetcher::new(binary.display().to_string());
    let source = Source::with_fetcher(&fetcher);
    let url = "https://www.instagram.com/p/ABC123/";
    let resolved = source
        .resolve(&Candidate::remote(Platform::Instagram, url), &downloads)
        .expect("a URL candidate resolves");
    // No JSON printed: the file is the contract, the metadata falls back to the
    // candidate rather than failing the fetch.
    assert_eq!(resolved.metadata.video_id, url);
    assert_eq!(resolved.metadata.source_platform, "instagram");
    let argv = std::fs::read_to_string(dir.join("argv.txt")).expect("argv");
    assert!(
        argv.contains(url),
        "the URL is passed through, not re-derived: {argv}"
    );
    assert!(
        !argv.contains("instagram.com/p/https"),
        "no URL inside a URL: {argv}"
    );
    // The file lands directly in the download directory, named by the URL's
    // last segment — not in a `downloads/https:/www.instagram.com/p/ABC123/`
    // tree that only exists because the script made it.
    assert_eq!(
        resolved.path.parent(),
        Some(downloads.as_path()),
        "the media file is written directly into the download directory"
    );
    assert_eq!(
        resolved.path.file_stem().and_then(|stem| stem.to_str()),
        Some("ABC123")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_real_fetcher_reports_a_dead_source_as_a_typed_failure() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("real-fail");
    let downloads = dir.join("downloads");
    let binary = script(
        &dir,
        "yt-dlp",
        "#!/bin/sh\necho 'ERROR: Unable to extract video data' >&2\nexit 1\n",
    );
    let fetcher = YtDlpFetcher::new(binary.display().to_string());
    let source = Source::with_fetcher(&fetcher);
    let error = source
        .resolve(&Candidate::remote(Platform::YouTube, "gone"), &downloads)
        .expect_err("a dead source must fail");
    match &error {
        SourceError::FetchFailed {
            platform,
            id,
            error,
        } => {
            assert_eq!(*platform, Platform::YouTube);
            assert_eq!(id, "gone");
            assert!(
                error.contains("Unable to extract video data"),
                "the platform's own sentence survives: {error}"
            );
        }
        other => panic!("expected FetchFailed, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_real_fetcher_reports_a_success_with_no_file_as_missing_media() {
    let _serial = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("real-nofile");
    let downloads = dir.join("downloads");
    // Exits 0 and writes nothing — the "success that is not a success". The
    // shipped ladder calls this "Downloaded file is empty or too small" and
    // moves on, so the fetcher's own sentence is what the caller sees.
    let binary = script(&dir, "yt-dlp", "#!/bin/sh\nexit 0\n");
    let fetcher = YtDlpFetcher::new(binary.display().to_string());
    let source = Source::with_fetcher(&fetcher);
    let error = source
        .resolve(&Candidate::remote(Platform::TikTok, "empty"), &downloads)
        .expect_err("a success with no file must fail");
    match &error {
        SourceError::FetchFailed {
            platform,
            id,
            error,
        } => {
            assert_eq!(*platform, Platform::TikTok);
            assert_eq!(id, "empty");
            assert!(
                error.contains("empty or too small"),
                "the shipped sentence: {error}"
            );
        }
        other => panic!("expected FetchFailed, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_fetcher_that_names_a_file_it_never_wrote_is_missing_media() {
    // The other half of the same contract: a fetcher that reports SUCCESS with
    // a path that is not there must not become a publish of a missing file.
    let dir = scratch("ghost-file");
    let mut scripted = ScriptedFetcher::new();
    scripted.media(Platform::YouTube, "ghost", dir.join("ghost.mp4"), None);
    let source = Source::with_fetcher(&scripted);
    let error = source
        .resolve(&Candidate::remote(Platform::YouTube, "ghost"), &dir)
        .expect_err("a success naming an absent file must fail");
    match &error {
        SourceError::MissingMedia { platform, id, path } => {
            assert_eq!(*platform, Platform::YouTube);
            assert_eq!(id, "ghost");
            assert!(path.ends_with("ghost.mp4"), "{path}");
        }
        other => panic!("expected MissingMedia, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_scripted_fetcher_can_be_used_as_a_trait_object() {
    // The seam the batch commands hold: `&dyn Fetcher`, not a concrete type.
    let dir = scratch("dyn");
    let file = dir.join("x.mp4");
    std::fs::write(&file, b"payload").expect("write media");
    let mut scripted = ScriptedFetcher::new();
    scripted.media(Platform::YouTube, "x", &file, None);
    let fetcher: &dyn Fetcher = &scripted;
    let fetched: FetchedMedia = fetcher
        .fetch(Platform::YouTube, "x", &dir)
        .expect("the trait object fetches");
    assert_eq!(fetched.path, file);
    let _ = std::fs::remove_dir_all(&dir);
}
