//! The yt-dlp sources: TikTok, YouTube and X (`src/xpst/sources/{tiktok,youtube,x}.py`).
//!
//! Each of the three shipped sources is the same shape — build a base command,
//! list a profile/channel with `--flat-playlist --dump-json`, download with a
//! list of format fallbacks — and they differ only in the URL, the cookie
//! source, the format ladder and the field mapping. [`YtDlpSpec`] carries those
//! differences as data so the command line and the parser exist once.
//!
//! **The binary is resolved the way the engine resolves it.** `XPST_YTDLP_PATH`
//! first (the Tauri-bundled resource), then `PATH`, then the venv's `bin/`, then
//! the platform fallbacks — `xpst_media`'s candidate list, which is the port of
//! `utils.platform.resolve_ytdlp_path`. A source that resolves no binary is a
//! named failure, not an empty list.
//!
//! **A non-zero exit with JSON on stdout is a success.** yt-dlp exits 1 for
//! extractor warnings while still printing every entry; the shipped TikTok
//! source treats that as "continue" and only fails when stdout is empty. That
//! distinction is the difference between "the profile has no new videos" and
//! "the fetch broke", so it is kept.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::candidate::Platform;
use crate::service::VideoMetadata;

/// One yt-dlp-backed source's differences.
#[derive(Debug, Clone)]
pub struct YtDlpSpec {
    /// The source name (`tiktok`, `youtube`, `x`).
    pub name: &'static str,
    /// The profile/channel URL to list.
    pub list_url: String,
    /// `--cookies <path>` when the file exists.
    pub cookies_file: Option<String>,
    /// `--cookies-from-browser <browser>` when the engine would probe for one.
    pub cookies_from_browser: bool,
    /// The format ladder, in the shipped order.
    pub formats: Vec<(&'static str, &'static str)>,
    /// The per-item URL builder, given the item id.
    pub item_url: fn(&str, &str) -> String,
    /// The caption field: `description` for TikTok/X, `title` for YouTube.
    pub caption_field: CaptionField,
    /// The author fallback when the item carries no uploader.
    pub author_fallback: String,
    /// The listing timeout, in seconds (the shipped per-source value).
    pub list_timeout_s: u64,
    /// The download timeout, in seconds.
    pub download_timeout_s: u64,
}

/// Which JSON field carries the caption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionField {
    /// `description` (TikTok, X).
    Description,
    /// `title` (YouTube).
    Title,
}

impl YtDlpSpec {
    /// The TikTok source's spec (`TikTokSource`).
    #[must_use]
    pub fn tiktok(
        username: &str,
        cookies_file: Option<String>,
        cookies_from_browser: bool,
    ) -> Self {
        Self {
            name: "tiktok",
            list_url: format!("https://www.tiktok.com/@{username}"),
            cookies_file,
            cookies_from_browser,
            formats: vec![
                (
                    "best_no_watermark",
                    "bv*[ext=mp4]+ba[ext=m4a]/bv*+ba/b[ext=mp4]/b",
                ),
                (
                    "h264_preferred",
                    "bv*[vcodec^=h264][ext=mp4]+ba[ext=m4a]/bv*+ba/b[ext=mp4]/b",
                ),
                ("best_with_watermark", "download"),
            ],
            item_url: |username, id| format!("https://www.tiktok.com/@{username}/video/{id}"),
            caption_field: CaptionField::Description,
            author_fallback: username.to_string(),
            list_timeout_s: 120,
            download_timeout_s: 180,
        }
    }

    /// The YouTube source's spec (`YouTubeSource`).
    #[must_use]
    pub fn youtube(channel_url: String, cookies_from_browser: bool) -> Self {
        Self {
            name: "youtube",
            list_url: channel_url,
            cookies_file: None,
            cookies_from_browser,
            formats: vec![
                (
                    "h264_preferred",
                    "bv*[vcodec^=h264][ext=mp4][width<=1920][height<=1920]+ba[ext=m4a]/bv*+ba/b[ext=mp4]/b",
                ),
                (
                    "best_mp4",
                    "bv*[ext=mp4][width<=1920][height<=1920]+ba[ext=m4a]/bv*+ba/b[ext=mp4]/b",
                ),
                ("best_quality", "bv*[width<=1920][height<=1920]+ba/b"),
            ],
            item_url: |_username, id| format!("https://www.youtube.com/watch?v={id}"),
            caption_field: CaptionField::Title,
            author_fallback: String::new(),
            list_timeout_s: 120,
            download_timeout_s: 600,
        }
    }

    /// The Instagram source's spec (`InstagramSource`), yt-dlp half.
    ///
    /// The shipped Instagram source is `instagrapi` (a Python library), so the
    /// *listing* half has no Rust equivalent and
    /// [`SourceService`](crate::service::SourceService) reports
    /// `SOURCE_NOT_PORTED`. A single candidate is different: yt-dlp extracts a
    /// public reel or post URL on its own, so the candidate fetch is real and
    /// this spec is what it runs. The format ladder is the shipped
    /// `best_mp4`/`best_quality` pair the other video sources use.
    #[must_use]
    pub fn instagram() -> Self {
        Self {
            name: "instagram",
            list_url: "https://www.instagram.com/".to_string(),
            cookies_file: None,
            cookies_from_browser: false,
            formats: vec![
                ("best_mp4", "bv*[ext=mp4]+ba[ext=m4a]/bv*+ba/b[ext=mp4]/b"),
                ("best_quality", "best"),
            ],
            item_url: |_username, id| format!("https://www.instagram.com/p/{id}/"),
            caption_field: CaptionField::Description,
            author_fallback: String::new(),
            list_timeout_s: 120,
            download_timeout_s: 300,
        }
    }

    /// The X source's spec (`XSource`), yt-dlp half.
    #[must_use]
    pub fn x(username: &str, cookies_file: Option<String>, cookies_from_browser: bool) -> Self {
        Self {
            name: "x",
            list_url: format!("https://x.com/{username}"),
            cookies_file,
            cookies_from_browser,
            formats: vec![
                ("best_mp4", "bv*[ext=mp4]+ba[ext=m4a]/bv*+ba/b[ext=mp4]/b"),
                ("best_quality", "best"),
            ],
            item_url: |username, id| format!("https://x.com/{username}/status/{id}"),
            caption_field: CaptionField::Description,
            author_fallback: username.to_string(),
            list_timeout_s: 120,
            download_timeout_s: 300,
        }
    }
}

/// A yt-dlp-backed source, bound to the binary it will run.
#[derive(Debug, Clone)]
pub struct YtDlpSource {
    spec: YtDlpSpec,
    binary: String,
}

impl YtDlpSource {
    /// Bind a spec to the resolved binary.
    ///
    /// `binary` is injected rather than resolved here so a test can point the
    /// source at a scripted executable without touching the process
    /// environment (which would race other tests).
    #[must_use]
    pub fn new(spec: YtDlpSpec, binary: impl Into<String>) -> Self {
        Self {
            spec,
            binary: binary.into(),
        }
    }

    /// The spec this source was built from.
    #[must_use]
    pub fn spec(&self) -> &YtDlpSpec {
        &self.spec
    }

    /// The binary this source runs.
    #[must_use]
    pub fn binary(&self) -> &str {
        &self.binary
    }

    /// `_build_base_command()`.
    ///
    /// The cookie half is the shipped order: an explicit `--cookies` file wins;
    /// otherwise a browser probe (only when the config asked for one) is tried
    /// and the first browser that answers `--version` is used.
    fn base_command(&self) -> Vec<String> {
        let mut command = vec![self.binary.clone()];
        if let Some(cookies) = &self.spec.cookies_file {
            let expanded = xpst_config::expand_home(cookies);
            if Path::new(&expanded).exists() {
                command.push("--cookies".to_string());
                command.push(expanded);
            }
        } else if self.spec.cookies_from_browser {
            for browser in browser_list() {
                let probe = Command::new(&self.binary)
                    .args(["--cookies-from-browser", &browser, "--version"])
                    .output();
                if probe.is_ok_and(|output| output.status.success()) {
                    command.push("--cookies-from-browser".to_string());
                    command.push(browser);
                    break;
                }
            }
        }
        command.extend([
            "--no-warnings".to_string(),
            "--no-check-certificates".to_string(),
            "--extractor-retries".to_string(),
            "3".to_string(),
            "--merge-output-format".to_string(),
            "mp4".to_string(),
        ]);
        command
    }

    /// `list_videos(max_count)`.
    ///
    /// A non-zero exit with stdout is a warning and the entries are parsed; a
    /// non-zero exit with no stdout is the shipped `RuntimeError` sentence
    /// (`Failed to fetch videos: <stderr[:200]>`).
    pub fn list_videos(&self, max_count: usize) -> Result<Vec<VideoMetadata>, String> {
        let mut command = self.base_command();
        command.extend([
            "--flat-playlist".to_string(),
            "--dump-json".to_string(),
            "--playlist-items".to_string(),
            format!("1:{max_count}"),
            self.spec.list_url.clone(),
        ]);
        let output = run(&command, self.spec.list_timeout_s)?;
        if !output.status.success() && output.stdout.trim().is_empty() {
            return Err(format!(
                "Failed to fetch videos: {}",
                truncate(&output.stderr, 200)
            ));
        }
        Ok(self.parse_entries(&output.stdout))
    }

    /// The `--dump-json` lines, one `VideoMetadata` per parseable line.
    fn parse_entries(&self, stdout: &str) -> Vec<VideoMetadata> {
        let mut videos = Vec::new();
        for line in stdout.trim().split('\n') {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(data) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let id = data
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let caption = match self.spec.caption_field {
                CaptionField::Description => data
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
                CaptionField::Title => data
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
            };
            let author = data
                .get("uploader")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    data.get("channel")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| self.spec.author_fallback.clone());
            let url = data
                .get("url")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| (self.spec.item_url)(&self.spec.author_fallback, &id));
            let mut extra = serde_json::json!({});
            if self.spec.name == "youtube" {
                extra = serde_json::json!({
                    "channel": data.get("channel").cloned().unwrap_or(serde_json::Value::Null),
                    "channel_id": data.get("channel_id").cloned().unwrap_or(serde_json::Value::Null),
                    "categories": data.get("categories").cloned().unwrap_or(serde_json::Value::Null),
                });
            }
            videos.push(VideoMetadata {
                video_id: id,
                url,
                caption: caption.to_string(),
                description: data
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                duration: data
                    .get("duration")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0),
                content_type: "video".to_string(),
                source_platform: self.spec.name.to_string(),
                author,
                media_paths: Vec::new(),
                // `timestamp=data.get("upload_date", "")` — the shipped
                // `list_videos` reads the same field for the 24-hour window.
                timestamp: data
                    .get("upload_date")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                extra,
            });
        }
        videos
    }

    /// `download(video_id, output_dir)`.
    ///
    /// The shipped ladder: an existing file larger than 1000 bytes is reused
    /// (`cached`); otherwise each format is tried in order and the first success
    /// wins. A bot-detection or unavailable-video sentence in stderr is the
    /// shipped `RuntimeError` and aborts the ladder; any other failure moves to
    /// the next format.
    pub fn download(&self, video_id: &str, output_dir: &Path) -> Result<Downloaded, String> {
        let url = (self.spec.item_url)(&self.spec.author_fallback, video_id);
        self.download_url(&url, video_id, output_dir)
    }

    /// The download ladder for an explicit item URL.
    ///
    /// Split out of [`Self::download`] so a candidate that already carries its
    /// URL (a `state.json` record, a `failures` row) is fetched from that URL
    /// instead of one re-derived from an id that is really a URL. The output
    /// file is still named by `video_id`, so the cached-file check and the
    /// caller's record key agree.
    ///
    /// `--print-json` is added to every attempt: yt-dlp then writes the item's
    /// own JSON to stdout as it downloads, which is where a candidate fetch gets
    /// its caption and duration. A run that prints nothing is still a success —
    /// the file is the contract.
    pub fn download_url(
        &self,
        url: &str,
        video_id: &str,
        output_dir: &Path,
    ) -> Result<Downloaded, String> {
        std::fs::create_dir_all(output_dir)
            .map_err(|error| format!("cannot create {}: {error}", output_dir.display()))?;
        let output_path = output_dir.join(format!("{}.mp4", file_stem(video_id)));
        if output_path.exists()
            && std::fs::metadata(&output_path)
                .map(|meta| meta.len())
                .unwrap_or(0)
                > 1000
        {
            return Ok(Downloaded {
                video_path: output_path.clone(),
                format_used: "cached".to_string(),
                metadata: None,
            });
        }

        let mut last_error = String::new();
        for (format_name, format_spec) in &self.spec.formats {
            let mut command = self.base_command();
            command.extend([
                "-f".to_string(),
                (*format_spec).to_string(),
                "--print-json".to_string(),
                "-o".to_string(),
                output_path.display().to_string(),
                url.to_string(),
            ]);
            let output = match run(&command, self.spec.download_timeout_s) {
                Ok(output) => output,
                Err(error) => {
                    last_error = error;
                    continue;
                }
            };
            if !output.status.success() {
                if output.stderr.contains("Sign in to confirm") {
                    return Err("Bot detection - try enabling browser cookies".to_string());
                }
                if output.stderr.contains("Video unavailable") {
                    return Err("Video unavailable".to_string());
                }
                if output.stderr.contains("Private video") {
                    return Err("Private video".to_string());
                }
                last_error = format!("Download failed: {}", truncate(&output.stderr, 200));
                continue;
            }
            if !output_path.exists()
                || std::fs::metadata(&output_path)
                    .map(|meta| meta.len())
                    .unwrap_or(0)
                    < 1000
            {
                last_error = "Downloaded file is empty or too small".to_string();
                continue;
            }
            return Ok(Downloaded {
                video_path: output_path.clone(),
                format_used: (*format_name).to_string(),
                metadata: last_json_line(&output.stdout),
            });
        }
        Err(if last_error.is_empty() {
            "All download formats failed".to_string()
        } else {
            last_error
        })
    }

    /// One item's [`VideoMetadata`] from its `--dump-json` / `--print-json`
    /// document.
    ///
    /// `id` is the candidate's own id, which wins over the document's `id`: a
    /// candidate fetched by URL may be a playlist item whose document id is the
    /// extractor's, and the caller's record key must stay the one it asked for.
    #[must_use]
    pub fn metadata_from_json(&self, data: &serde_json::Value, id: &str) -> VideoMetadata {
        let caption = match self.spec.caption_field {
            CaptionField::Description => data
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
            CaptionField::Title => data
                .get("title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        };
        let author = data
            .get("uploader")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                data.get("channel")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| self.spec.author_fallback.clone());
        let url = data
            .get("webpage_url")
            .and_then(serde_json::Value::as_str)
            .or_else(|| data.get("url").and_then(serde_json::Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| (self.spec.item_url)(&self.spec.author_fallback, id));
        let mut extra = serde_json::json!({});
        if self.spec.name == "youtube" {
            extra = serde_json::json!({
                "channel": data.get("channel").cloned().unwrap_or(serde_json::Value::Null),
                "channel_id": data.get("channel_id").cloned().unwrap_or(serde_json::Value::Null),
                "categories": data.get("categories").cloned().unwrap_or(serde_json::Value::Null),
            });
        }
        VideoMetadata {
            video_id: id.to_string(),
            url,
            caption: caption.to_string(),
            description: data
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            duration: data
                .get("duration")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0),
            content_type: "video".to_string(),
            source_platform: self.spec.name.to_string(),
            author,
            media_paths: Vec::new(),
            timestamp: data
                .get("upload_date")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            extra,
        }
    }
}

/// What a yt-dlp download produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Downloaded {
    /// The downloaded file.
    pub video_path: PathBuf,
    /// `"cached"` or the format name that succeeded.
    pub format_used: String,
    /// The item's own JSON, when the run printed one (`--print-json`).
    ///
    /// `None` for a cached file (nothing ran) and for a run that printed
    /// nothing; the caller then fills the metadata in from the candidate.
    pub metadata: Option<serde_json::Value>,
}

/// The shipped [`Fetcher`](crate::candidate::Fetcher): one candidate, one
/// `yt-dlp` child process.
///
/// This is the real network half of [`Source`](crate::candidate::Source) and it
/// is the same mechanism the listing half uses — the binary, the cookie
/// handling, the format ladder and the failure sentences are
/// [`YtDlpSource`]'s, so a candidate fetch and a profile listing cannot disagree
/// about what a download is.
///
/// **A candidate may be an id or a URL.** The shipped `download(video_id, …)`
/// builds the item URL from the id; a caller that already holds the URL (a
/// `state.json` record, a `failures` row) passes it through unchanged, because
/// re-deriving it from an id that is really a URL produces a URL inside a URL.
///
/// **The metadata comes from the download itself.** `--print-json` makes yt-dlp
/// write the item's own JSON to stdout while it downloads, so the caption,
/// duration and author are the platform's, not a guess from the file name. A
/// run that prints nothing still succeeds — the file is the contract — and the
/// caller fills the metadata in from the candidate.
pub struct YtDlpFetcher {
    binary: String,
    cookies_file: Option<String>,
    cookies_from_browser: bool,
}

impl YtDlpFetcher {
    /// Bind the fetcher to the resolved binary.
    #[must_use]
    pub fn new(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            cookies_file: None,
            cookies_from_browser: false,
        }
    }

    /// Use an explicit cookie file (the shipped `--cookies` order).
    #[must_use]
    pub fn with_cookies_file(mut self, cookies_file: Option<String>) -> Self {
        self.cookies_file = cookies_file;
        self
    }

    /// Probe a browser for cookies when no file is configured.
    #[must_use]
    pub fn with_cookies_from_browser(mut self, probe: bool) -> Self {
        self.cookies_from_browser = probe;
        self
    }

    /// The spec for one platform, with this fetcher's cookie settings.
    ///
    /// The list URL is unused by a candidate fetch (the candidate names its own
    /// item), so it is the platform's profile URL — the same value the listing
    /// half would use, which keeps the two specs identical apart from the URL.
    fn spec(&self, platform: Platform) -> YtDlpSpec {
        let mut spec = match platform {
            Platform::TikTok => YtDlpSpec::tiktok("", None, false),
            Platform::YouTube => YtDlpSpec::youtube(String::new(), false),
            Platform::Instagram => YtDlpSpec::instagram(),
            // `Source` never routes a local candidate here; the arm exists so
            // the match is total without an `unreachable!()`.
            Platform::Local => YtDlpSpec::tiktok("", None, false),
        };
        spec.cookies_file = self.cookies_file.clone();
        spec.cookies_from_browser = self.cookies_from_browser;
        spec
    }
}

impl crate::candidate::Fetcher for YtDlpFetcher {
    fn fetch(
        &self,
        platform: Platform,
        id: &str,
        output_dir: &Path,
    ) -> Result<crate::candidate::FetchedMedia, String> {
        let spec = self.spec(platform);
        let source = YtDlpSource::new(spec, self.binary.clone());
        let url = if id.starts_with("http://") || id.starts_with("https://") {
            id.to_string()
        } else {
            (source.spec().item_url)(&source.spec().author_fallback, id)
        };
        let downloaded = source.download_url(&url, id, output_dir)?;
        let metadata = downloaded
            .metadata
            .as_ref()
            .map(|data| source.metadata_from_json(data, id));
        Ok(crate::candidate::FetchedMedia {
            path: downloaded.video_path,
            metadata,
            format_used: downloaded.format_used,
        })
    }
}

/// One child-process result.
struct Output {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

/// Run a command with a timeout, decoding both streams lossily.
///
/// `std::process` has no timeout, so the child is polled: a download that hangs
/// must not hang the whole run. The shipped engine uses `asyncio.wait_for` /
/// `subprocess.run(timeout=…)` for the same reason.
fn run(command: &[String], timeout_s: u64) -> Result<Output, String> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| "empty command".to_string())?;
    let mut child = Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot run {program}: {error}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_s);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{program} timed out after {timeout_s}s"));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => return Err(format!("cannot wait for {program}: {error}")),
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("cannot read {program}'s output: {error}"))?;
    Ok(Output {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// `stderr[:limit]` on a character boundary.
fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// The file stem a download is written under.
///
/// A candidate id is usually a plain id (`111`, `ABC123`), but a candidate may
/// be a URL — a `state.json` record or a `failures` row carries one — and
/// `output_dir.join(format!("{url}.mp4"))` would build a nested path
/// (`downloads/https:/www.example.com/p/ABC/.mp4`) that `create_dir_all` never
/// made. The last non-empty path segment is the id the platform itself uses, so
/// that is the stem; a segment that is not a safe file name falls back to
/// `media`, which keeps the file inside `output_dir` whatever the URL says.
fn file_stem(video_id: &str) -> String {
    let candidate = if video_id.contains("://") {
        video_id
            .split(['?', '#'])
            .next()
            .unwrap_or(video_id)
            .trim_end_matches('/')
            .rsplit('/')
            .find(|segment| !segment.is_empty())
            .unwrap_or("media")
    } else {
        video_id
    };
    let safe = !candidate.is_empty()
        && candidate != "."
        && candidate != ".."
        && candidate
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character));
    if safe {
        candidate.to_string()
    } else {
        "media".to_string()
    }
}

/// The last line of `stdout` that parses as a JSON object.
///
/// `--print-json` writes one document per item; a run that also prints
/// progress or a warning to stdout leaves the document last, and a run that
/// prints nothing answers `None` rather than an error — the file is the
/// contract, the metadata is a bonus.
fn last_json_line(stdout: &str) -> Option<serde_json::Value> {
    stdout
        .lines()
        .rev()
        .filter(|line| line.trim_start().starts_with('{'))
        .find_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
}

/// `utils.platform.get_browser_list()` — the browsers the engine probes.
fn browser_list() -> Vec<String> {
    vec![
        "chrome".to_string(),
        "firefox".to_string(),
        "safari".to_string(),
        "edge".to_string(),
        "brave".to_string(),
        "chromium".to_string(),
    ]
}

/// `utils.platform.resolve_ytdlp_path()`: the binary this engine would run.
///
/// `XPST_YTDLP_PATH` (when it exists), then `PATH`, then the venv's `bin/`, then
/// the platform fallbacks — `xpst_media`'s candidate order, which is the port of
/// the shipped resolver. `None` means no binary was found, which the caller
/// reports as a named failure.
#[must_use]
pub fn resolve_binary() -> Option<String> {
    xpst_media::resolve_ytdlp()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tiktok_ladder_is_the_shipped_one() {
        let spec = YtDlpSpec::tiktok("someone", None, false);
        let names: Vec<&str> = spec.formats.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            vec!["best_no_watermark", "h264_preferred", "best_with_watermark"]
        );
        assert_eq!(
            spec.formats[0].1,
            "bv*[ext=mp4]+ba[ext=m4a]/bv*+ba/b[ext=mp4]/b"
        );
        assert_eq!(spec.formats[2].1, "download");
    }

    #[test]
    fn the_youtube_ladder_is_the_shipped_one() {
        let spec = YtDlpSpec::youtube("https://www.youtube.com/@someone/videos".to_string(), false);
        let names: Vec<&str> = spec.formats.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, vec!["h264_preferred", "best_mp4", "best_quality"]);
        assert_eq!(spec.caption_field, CaptionField::Title);
    }

    #[test]
    fn the_x_ladder_is_the_shipped_one() {
        let spec = YtDlpSpec::x("someone", None, false);
        let names: Vec<&str> = spec.formats.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, vec!["best_mp4", "best_quality"]);
        assert_eq!(spec.formats[1].1, "best");
    }

    #[test]
    fn a_non_zero_exit_with_entries_still_parses() {
        let spec = YtDlpSpec::tiktok("someone", None, false);
        let source = YtDlpSource::new(spec, "/bin/true");
        let entries = source.parse_entries(
            "{\"id\":\"1\",\"description\":\"first\"}\n{\"id\":\"2\",\"description\":\"second\"}\n",
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].video_id, "1");
        assert_eq!(entries[1].caption, "second");
    }

    #[test]
    fn a_url_candidate_is_written_under_its_last_segment() {
        // A URL candidate must not become a nested path: `downloads/https:/…`
        // is a directory `create_dir_all` never made, so the download would
        // fail with a confusing "cannot create" instead of fetching.
        assert_eq!(file_stem("https://www.instagram.com/p/ABC123/"), "ABC123");
        assert_eq!(
            file_stem("https://www.tiktok.com/@someone/video/111?is_from_webapp=1"),
            "111"
        );
        assert_eq!(file_stem("111"), "111");
        assert_eq!(file_stem("clip_1"), "clip_1");
        // A segment that is not a safe file name cannot escape the directory.
        assert_eq!(file_stem("https://example.invalid/.."), "media");
        // A URL with no path falls back to its host, which is still a safe stem.
        assert_eq!(file_stem("https://example.invalid/"), "example.invalid");
        assert_eq!(file_stem("https://example.invalid/a%20b"), "media");
    }

    #[test]
    fn a_line_that_is_not_json_is_skipped() {
        let spec = YtDlpSpec::youtube("https://www.youtube.com/@x/videos".to_string(), false);
        let source = YtDlpSource::new(spec, "/bin/true");
        let entries = source.parse_entries("not json\n{\"id\":\"abc\",\"title\":\"t\"}\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].caption, "t");
    }
}
