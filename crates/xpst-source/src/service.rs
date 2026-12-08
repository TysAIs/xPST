//! The source service (`src/xpst/services/source_service.py`).
//!
//! One question — *what is new at this source?* — asked by `run`, `watch`,
//! `backfill` and `schedule run`. The service owns three facts the shipped
//! engine keeps in one place:
//!
//! 1. **Which sources exist.** TikTok is always attempted; YouTube, X and
//!    Instagram are initialised only when their account is enabled and named;
//!    local is initialised when `local_path` is set. A source that cannot be
//!    initialised is absent, not an error.
//! 2. **A fetch failure is recorded, not swallowed.** `health.sources.<name>`
//!    carries `status`, `last_error`, `last_error_at` and `consecutive_failures`
//!    (issue #296), and a later success clears them. [`FetchOutcome`] keeps the
//!    failure visible to the caller so a run can report it instead of printing
//!    `no_new_videos` for a source that never answered.
//! 3. **"New" means not posted everywhere.** `filter_new` keeps a video that is
//!    missing from at least one enabled destination, so a partial post is
//!    retried rather than skipped — and a run with no destination keeps nothing
//!    (every video would vacuously look fully posted).

use std::path::Path;

use serde_json::Value;
use xpst_config::Value as YamlValue;

use crate::local::LocalSource;
use crate::ytdlp::{resolve_binary, YtDlpSource, YtDlpSpec};

/// One item a source returned (`VideoMetadata`).
#[derive(Debug, Clone, PartialEq)]
pub struct VideoMetadata {
    /// The source's own id (`tiktok:123` is composed by the caller).
    pub video_id: String,
    /// The item's URL, or the local file path.
    pub url: String,
    /// The caption the post would carry.
    pub caption: String,
    /// The item's own description, when it has one.
    pub description: String,
    /// Duration in seconds, `0.0` when the source does not report one.
    pub duration: f64,
    /// `video`, `image`, `carousel_video`, `carousel_image`, `carousel_mixed`.
    pub content_type: String,
    /// The source platform name.
    pub source_platform: String,
    /// The author, when the source reports one.
    pub author: String,
    /// The media files this item carries (one for a video, several for a
    /// carousel). A source that has not downloaded yet leaves it empty.
    pub media_paths: Vec<String>,
    /// The item's own creation stamp (`upload_date`), when the source reports
    /// one. `Monitor._is_too_old` reads it for the bidirectional cycle's 24-hour
    /// window; empty means "the source did not say", which is never too old.
    pub timestamp: String,
    /// Source-specific fields (YouTube's channel, a local file's size).
    pub extra: Value,
}

impl VideoMetadata {
    /// The `video_id` the state document keys on.
    ///
    /// A source id is namespaced (`tiktok:123`) so two platforms cannot collide
    /// on the same numeric id — the shipped engine's composite-key rule.
    #[must_use]
    pub fn composite_id(&self) -> String {
        format!("{}:{}", self.source_platform, self.video_id)
    }
}

/// What a fetch did.
#[derive(Debug, Clone, PartialEq)]
pub enum FetchOutcome {
    /// The source answered. An empty list is the honest "nothing new".
    Fetched(Vec<VideoMetadata>),
    /// The source could not be asked, with its own sentence.
    ///
    /// This is a per-candidate failure, never a silent skip: `run` reports it
    /// and exits non-zero rather than claiming there was nothing to post.
    Failed {
        /// The source name.
        source: String,
        /// The source's own error sentence.
        error: String,
    },
    /// The source is not configured (no username, no channel, no path).
    ///
    /// The shipped engine logs this and returns an empty list; it is kept
    /// distinct from [`FetchOutcome::Failed`] because "you have not configured
    /// TikTok" is not "TikTok is broken".
    Unconfigured {
        /// The source name.
        source: String,
        /// The shipped sentence naming the missing field.
        reason: String,
    },
}

impl FetchOutcome {
    /// The videos, or an empty slice for a failure.
    #[must_use]
    pub fn videos(&self) -> &[VideoMetadata] {
        match self {
            Self::Fetched(videos) => videos,
            _ => &[],
        }
    }

    /// True when the source answered (even with nothing).
    #[must_use]
    pub fn answered(&self) -> bool {
        matches!(self, Self::Fetched(_))
    }
}

/// The source service.
pub struct SourceService {
    /// The config view the account fields come from.
    view: xpst_surface::config_view::ConfigView,
    /// The config directory (for `health.sources` writes).
    config_dir: std::path::PathBuf,
    /// The resolved yt-dlp binary, or `None` when none was found.
    binary: Option<String>,
}

impl SourceService {
    /// Build the service for a config view.
    ///
    /// The binary is resolved once, at construction, so a run that lists three
    /// sources does not re-walk `PATH` three times — and so a test can inject
    /// one through `XPST_YTDLP_PATH` without racing another test.
    #[must_use]
    pub fn new(view: xpst_surface::config_view::ConfigView, config_dir: &Path) -> Self {
        Self {
            view,
            config_dir: config_dir.to_path_buf(),
            binary: resolve_binary(),
        }
    }

    /// Build the service with an explicit binary (the test seam).
    #[must_use]
    pub fn with_binary(
        view: xpst_surface::config_view::ConfigView,
        config_dir: &Path,
        binary: Option<String>,
    ) -> Self {
        Self {
            view,
            config_dir: config_dir.to_path_buf(),
            binary,
        }
    }

    /// The config view.
    #[must_use]
    pub fn view(&self) -> &xpst_surface::config_view::ConfigView {
        &self.view
    }

    /// The names of the sources this profile initialises, in the shipped order.
    ///
    /// TikTok always; YouTube when enabled and a channel is set; X when enabled
    /// and a username is set; Instagram when enabled and a username is set;
    /// local when `local_path` is set.
    #[must_use]
    pub fn enabled_source_names(&self) -> Vec<String> {
        let mut names = vec!["tiktok".to_string()];
        if self.enabled("youtube") && !self.field("youtube", "channel_id").is_empty() {
            names.push("youtube".to_string());
        }
        if self.enabled("x") && !self.field("x", "username").is_empty() {
            names.push("x".to_string());
        }
        if self.enabled("instagram") && !self.field("instagram", "username").is_empty() {
            names.push("instagram".to_string());
        }
        if !self.local_path().is_empty() {
            names.push("local".to_string());
        }
        names
    }

    /// The sources the shipped engine actually INITIALISED, in its own order.
    ///
    /// `CrossPostEngine.__init__` builds `self._sources` — the map
    /// `Monitor.check_all_sources` iterates — and it is narrower than
    /// [`Self::enabled_source_names`]: TikTok only when a username is set,
    /// YouTube only when a channel is set, X only when a username is set,
    /// Instagram only when a username is set, local only when `local_path` is
    /// set. A source with no account field is simply absent, so the
    /// bidirectional cycle never asks it (and never reports it as a failure).
    #[must_use]
    pub fn initialised_source_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if !self.field("tiktok", "username").is_empty() {
            names.push("tiktok".to_string());
        }
        if !self.field("youtube", "channel_id").is_empty() {
            names.push("youtube".to_string());
        }
        if !self.field("x", "username").is_empty() {
            names.push("x".to_string());
        }
        if !self.field("instagram", "username").is_empty() {
            names.push("instagram".to_string());
        }
        if !self.local_path().is_empty() {
            names.push("local".to_string());
        }
        names
    }

    /// `accounts.<platform>.enabled`, defaulting to the shipped `True`.
    fn enabled(&self, platform: &str) -> bool {
        match self.view.raw(platform, "enabled") {
            Some(YamlValue::Bool(value)) => *value,
            Some(YamlValue::String(text)) => matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes"
            ),
            Some(YamlValue::Number(number)) => number.as_i64().is_some_and(|value| value != 0),
            Some(YamlValue::Null) | None => true,
            _ => true,
        }
    }

    /// A text field of an account, empty when absent.
    fn field(&self, platform: &str, name: &str) -> String {
        self.view.python_text(platform, name)
    }

    /// `config.local_path` — the top-level key the shipped engine reads.
    fn local_path(&self) -> String {
        self.view
            .document()
            .get("local_path")
            .and_then(YamlValue::as_str)
            .unwrap_or_default()
            .to_string()
    }

    /// `video.download_dir`, expanded, with the shipped default.
    #[must_use]
    pub fn download_dir(&self) -> std::path::PathBuf {
        let raw = self
            .view
            .document()
            .get("video")
            .and_then(|section| section.get("download_dir"))
            .and_then(YamlValue::as_str)
            .unwrap_or("~/.xpst/downloads");
        let fixed = raw
            .replace(".crosspstr", ".xpst")
            .replace("crosspstr", "xpst");
        std::path::PathBuf::from(xpst_config::expand_home(&fixed))
    }

    /// `schedule.check_interval`, defaulting to the shipped 900 seconds.
    #[must_use]
    pub fn check_interval(&self) -> i64 {
        self.view
            .document()
            .get("schedule")
            .and_then(|section| section.get("check_interval"))
            .and_then(YamlValue::as_i64)
            .unwrap_or(900)
    }

    /// `fetch_new_videos(source, max_count)`.
    ///
    /// The failure is recorded in `health.sources.<name>` before it is returned,
    /// so `xpst health` degrades visibly even when the caller only logs the
    /// outcome — the shipped issue-#296 behaviour.
    pub fn fetch(&self, source: &str, max_count: usize) -> FetchOutcome {
        let outcome = self.fetch_inner(source, max_count);
        match &outcome {
            FetchOutcome::Fetched(_) => self.record_success(source),
            FetchOutcome::Failed { error, .. } => self.record_failure(source, error),
            // The shipped `list_videos` RAISES `ValueError("<source> username
            // not configured")` for an unconfigured source, and
            // `fetch_new_videos` catches it and records the failure — so an
            // unconfigured source is a recorded `health.sources.<name>` error,
            // not a silent empty list.
            FetchOutcome::Unconfigured { reason, .. } => self.record_failure(source, reason),
        }
        outcome
    }

    /// The fetch itself, without the health bookkeeping.
    fn fetch_inner(&self, source: &str, max_count: usize) -> FetchOutcome {
        match source {
            "local" => self.fetch_local(max_count),
            "tiktok" => self.fetch_ytdlp(self.tiktok_spec(), max_count),
            "youtube" => self.fetch_ytdlp(self.youtube_spec(), max_count),
            "x" => self.fetch_ytdlp(self.x_spec(), max_count),
            "instagram" => self.fetch_instagram(),
            other => FetchOutcome::Failed {
                source: other.to_string(),
                error: format!("No {other} source available"),
            },
        }
    }

    /// The TikTok spec, or the shipped "not configured" sentence.
    fn tiktok_spec(&self) -> Result<YtDlpSpec, String> {
        let username = self.field("tiktok", "username");
        if username.is_empty() {
            return Err("TikTok username not configured".to_string());
        }
        let cookies_file = self
            .view
            .raw("tiktok", "cookies_file")
            .and_then(YamlValue::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let cookies_from_browser = self
            .view
            .raw("tiktok", "cookies_from_browser")
            .is_some_and(|value| value.as_bool().unwrap_or(false));
        Ok(YtDlpSpec::tiktok(
            &username,
            cookies_file,
            cookies_from_browser,
        ))
    }

    /// The YouTube spec, or the shipped "not configured" sentence.
    fn youtube_spec(&self) -> Result<YtDlpSpec, String> {
        let channel = {
            let channel_id = self.field("youtube", "channel_id");
            if channel_id.is_empty() {
                self.field("youtube", "username")
            } else {
                channel_id
            }
        };
        if channel.is_empty() {
            return Err(
                "YouTube channel not configured. Add 'channel_id' to accounts.youtube in config."
                    .to_string(),
            );
        }
        let url = if let Some(handle) = channel.strip_prefix('@') {
            format!("https://www.youtube.com/{handle}")
        } else if channel.starts_with("UC") {
            format!("https://www.youtube.com/channel/{channel}")
        } else {
            format!("https://www.youtube.com/@{channel}")
        };
        let url = if url.contains("/videos") {
            url
        } else {
            format!("{}/videos", url.trim_end_matches('/'))
        };
        let cookies_from_browser = self
            .view
            .raw("tiktok", "cookies_from_browser")
            .is_some_and(|value| value.as_bool().unwrap_or(false));
        Ok(YtDlpSpec::youtube(url, cookies_from_browser))
    }

    /// The X spec, or the shipped "not configured" sentence.
    fn x_spec(&self) -> Result<YtDlpSpec, String> {
        let username = self.field("x", "username");
        if username.is_empty() {
            return Err(
                "X username not configured. Add 'username' to accounts.x in config.".to_string(),
            );
        }
        let cookies_file = self
            .view
            .raw("x", "cookies_file")
            .and_then(YamlValue::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let cookies_from_browser = self
            .view
            .raw("tiktok", "cookies_from_browser")
            .is_some_and(|value| value.as_bool().unwrap_or(false));
        Ok(YtDlpSpec::x(&username, cookies_file, cookies_from_browser))
    }

    /// A yt-dlp fetch: the spec's own "not configured" sentence, then the
    /// binary, then the listing.
    fn fetch_ytdlp(&self, spec: Result<YtDlpSpec, String>, max_count: usize) -> FetchOutcome {
        let spec = match spec {
            Ok(spec) => spec,
            Err(reason) => {
                return FetchOutcome::Unconfigured {
                    source: "unknown".to_string(),
                    reason,
                }
            }
        };
        let source = spec.name.to_string();
        let Some(binary) = self.binary.clone() else {
            return FetchOutcome::Failed {
                source,
                error: "yt-dlp not found (set XPST_YTDLP_PATH or install yt-dlp)".to_string(),
            };
        };
        let ytdlp = YtDlpSource::new(spec, binary);
        match ytdlp.list_videos(max_count) {
            Ok(videos) => FetchOutcome::Fetched(videos),
            Err(error) => FetchOutcome::Failed { source, error },
        }
    }

    /// The local fetch: the configured path, then the listing.
    fn fetch_local(&self, max_count: usize) -> FetchOutcome {
        let path = self.local_path();
        if path.is_empty() {
            return FetchOutcome::Unconfigured {
                source: "local".to_string(),
                reason: "No local path configured. Call set_path() or add 'local_path' to config."
                    .to_string(),
            };
        }
        let mut source = LocalSource::new();
        source.set_path(&path);
        match source.list_videos(max_count) {
            Ok(videos) => FetchOutcome::Fetched(videos),
            Err(error) => FetchOutcome::Failed {
                source: "local".to_string(),
                error,
            },
        }
    }

    /// The Instagram fetch.
    ///
    /// The shipped source is `instagrapi`, a Python library with no CLI
    /// counterpart, so this engine cannot list an Instagram profile. The two
    /// honest answers are the shipped "not configured" sentence (no username)
    /// and a named `SOURCE_NOT_PORTED` failure — never an empty list, which
    /// would read as "nothing new".
    fn fetch_instagram(&self) -> FetchOutcome {
        if self.field("instagram", "username").is_empty() {
            return FetchOutcome::Unconfigured {
                source: "instagram".to_string(),
                reason: "Instagram username not configured. Add 'username' to accounts.instagram \
                         in config."
                    .to_string(),
            };
        }
        FetchOutcome::Failed {
            source: "instagram".to_string(),
            error: "SOURCE_NOT_PORTED: the Instagram source is instagrapi (a Python library); \
                    this engine has no equivalent, so nothing was fetched"
                .to_string(),
        }
    }

    /// `download(source, video_id, output_dir)`: fetch one item's media.
    ///
    /// The local source copies the file; a yt-dlp source runs the format ladder.
    /// A source that cannot download is a per-candidate failure — the caller
    /// reports it and moves on, exactly as the shipped `_process_video` does.
    pub fn download(
        &self,
        source: &str,
        video_id: &str,
        output_dir: &Path,
    ) -> Result<String, String> {
        match source {
            "local" => {
                let path = self.local_path();
                if path.is_empty() {
                    return Err(
                        "No local path configured. Call set_path() or add 'local_path' to config."
                            .to_string(),
                    );
                }
                let mut local = LocalSource::new();
                local.set_path(&path);
                local
                    .download(video_id, output_dir)
                    .map(|downloaded| downloaded.video_path.display().to_string())
            }
            "tiktok" | "youtube" | "x" => {
                let spec = match source {
                    "tiktok" => self.tiktok_spec(),
                    "youtube" => self.youtube_spec(),
                    _ => self.x_spec(),
                };
                let spec = spec?;
                let Some(binary) = self.binary.clone() else {
                    return Err(
                        "yt-dlp not found (set XPST_YTDLP_PATH or install yt-dlp)".to_string()
                    );
                };
                let ytdlp = YtDlpSource::new(spec, binary);
                ytdlp
                    .download(video_id, output_dir)
                    .map(|downloaded| downloaded.video_path.display().to_string())
            }
            other => Err(format!("No {other} source available")),
        }
    }

    /// `filter_new(videos, state, platforms)`.
    ///
    /// A video is new when at least one destination has not posted it. With no
    /// destination every video vacuously looks fully posted, so the shipped
    /// engine keeps nothing and warns — reproduced here as an empty result.
    ///
    /// **The key is the RAW `video_id`, not the composite one.** The shipped
    /// `filter_new` asks `state.is_video_posted(video.video_id, platform)`, and
    /// `StateManager.mark_video_posted` keys `posted_videos` by the id the
    /// engine passed — which for a run is the source's own id (`111`, `clip1`).
    /// Asking under `tiktok:111` finds nothing, so every candidate looks new and
    /// `run`/`watch` re-publish the same video on every cycle.
    #[must_use]
    pub fn filter_new(
        videos: Vec<VideoMetadata>,
        state: &Value,
        platforms: &[String],
    ) -> Vec<VideoMetadata> {
        if platforms.is_empty() {
            return Vec::new();
        }
        videos
            .into_iter()
            .filter(|video| {
                platforms
                    .iter()
                    .any(|platform| !is_posted(state, &video.video_id, platform))
            })
            .collect()
    }

    /// `StateManager.record_source_fetch_failure`.
    fn record_failure(&self, source: &str, error: &str) {
        let Ok(mut manager) = xpst_state::StateManager::open(&self.config_dir) else {
            return;
        };
        let now = utc_now_iso();
        let _ = manager.update_health(|health| {
            let entry = health.sources.entry(source.to_string()).or_insert_with(|| {
                serde_json::to_value(xpst_state::SourceHealth::default()).unwrap_or(Value::Null)
            });
            let Some(entry) = entry.as_object_mut() else {
                return;
            };
            entry.insert("status".to_string(), serde_json::json!("error"));
            entry.insert("last_error".to_string(), serde_json::json!(error));
            entry.insert("last_error_at".to_string(), serde_json::json!(now));
            let failures = entry
                .get("consecutive_failures")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            entry.insert(
                "consecutive_failures".to_string(),
                serde_json::json!(failures),
            );
        });
    }

    /// `StateManager.record_source_fetch_success` — a no-op when the source was
    /// never failing, so a healthy tick does not churn the state file.
    fn record_success(&self, source: &str) {
        let Ok(mut manager) = xpst_state::StateManager::open(&self.config_dir) else {
            return;
        };
        let failing = manager
            .state()
            .health
            .sources
            .get(source)
            .is_some_and(|entry| {
                entry
                    .get("last_error")
                    .is_some_and(|error| !error.is_null())
                    || entry
                        .get("consecutive_failures")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        > 0
            });
        if !failing {
            return;
        }
        let now = utc_now_iso();
        let _ = manager.update_health(|health| {
            let entry = health.sources.entry(source.to_string()).or_insert_with(|| {
                serde_json::to_value(xpst_state::SourceHealth::default()).unwrap_or(Value::Null)
            });
            let Some(entry) = entry.as_object_mut() else {
                return;
            };
            entry.insert("status".to_string(), serde_json::json!("ok"));
            entry.insert("last_error".to_string(), Value::Null);
            entry.insert("last_error_at".to_string(), Value::Null);
            entry.insert("consecutive_failures".to_string(), serde_json::json!(0));
            entry.insert("last_success".to_string(), serde_json::json!(now));
        });
    }
}

/// `StateManager.is_posted(video_id, platform)`: a recorded destination that is
/// not a tombstone.
///
/// An EMPTY destination object is not a post — the shipped `is_posted` asks
/// `if not entry: return False`, and the engine writes `posted_to: {}` for a
/// failed attempt. Answering `true` there made a failed candidate look published
/// and stopped the next cycle from retrying it.
fn is_posted(state: &Value, video_id: &str, platform: &str) -> bool {
    let Some(entry) = state
        .get("posted_videos")
        .and_then(|videos| videos.get(video_id))
        .and_then(|video| video.get("posted_to"))
        .and_then(|posted| posted.get(platform))
    else {
        return false;
    };
    if entry.is_null() {
        return false;
    }
    if entry.as_object().is_some_and(serde_json::Map::is_empty) {
        return false;
    }
    !entry
        .get("deleted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// `_utc_now_iso()`: `datetime.now(timezone.utc).isoformat()`.
fn utc_now_iso() -> String {
    // `StateManager._utc_now_iso()`: `datetime.now(timezone.utc)` with the
    // tzinfo STRIPPED, so the persisted stamp is naive UTC
    // (`YYYY-MM-DDTHH:MM:SS.ffffff`, no offset). The `+00:00` suffix was a
    // different document for the same fact.
    jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%.6f")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str, platform: &str) -> VideoMetadata {
        VideoMetadata {
            video_id: id.to_string(),
            url: String::new(),
            caption: String::new(),
            description: String::new(),
            duration: 0.0,
            content_type: "video".to_string(),
            source_platform: platform.to_string(),
            author: String::new(),
            media_paths: Vec::new(),
            timestamp: String::new(),
            extra: Value::Null,
        }
    }

    #[test]
    fn a_composite_id_namespaces_the_source() {
        assert_eq!(video("123", "tiktok").composite_id(), "tiktok:123");
    }

    #[test]
    fn filter_new_keeps_a_partially_posted_video() {
        // The shipped engine keys `posted_videos` by the RAW source id.
        let state = serde_json::json!({
            "posted_videos": {
                "1": {"posted_to": {"youtube": {"id": "abc"}}},
                "2": {"posted_to": {"youtube": {"id": "def"}, "x": {"id": "ghi"}}},
            }
        });
        let platforms = vec!["youtube".to_string(), "x".to_string()];
        let kept = SourceService::filter_new(
            vec![video("1", "tiktok"), video("2", "tiktok")],
            &state,
            &platforms,
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].video_id, "1");
    }

    #[test]
    fn a_fully_posted_video_is_not_new() {
        // The regression this pins: asking under `tiktok:1` finds nothing, so
        // every candidate looked new and `run`/`watch` re-published forever.
        let state = serde_json::json!({
            "posted_videos": {
                "1": {"posted_to": {"youtube": {"id": "abc"}, "x": {"id": "def"}}},
            }
        });
        let platforms = vec!["youtube".to_string(), "x".to_string()];
        let kept = SourceService::filter_new(vec![video("1", "tiktok")], &state, &platforms);
        assert!(kept.is_empty());
    }

    #[test]
    fn a_tombstone_is_not_a_post() {
        let state = serde_json::json!({
            "posted_videos": {
                "1": {"posted_to": {"youtube": {"id": "abc", "deleted": true}}},
            }
        });
        let platforms = vec!["youtube".to_string()];
        let kept = SourceService::filter_new(vec![video("1", "tiktok")], &state, &platforms);
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn an_empty_destination_object_is_not_a_post() {
        // The shipped `is_posted` asks `if not entry: return False`; the engine
        // writes `posted_to: {}` for a failed attempt, so a record with an empty
        // destination must still be a candidate.
        let state = serde_json::json!({
            "posted_videos": {
                "1": {"posted_to": {"youtube": {}}},
            }
        });
        let platforms = vec!["youtube".to_string()];
        let kept = SourceService::filter_new(vec![video("1", "tiktok")], &state, &platforms);
        assert_eq!(kept.len(), 1, "an empty destination is not a post");
    }

    #[test]
    fn no_destination_keeps_nothing() {
        let state = serde_json::json!({"posted_videos": {}});
        let kept = SourceService::filter_new(vec![video("1", "tiktok")], &state, &[]);
        assert!(kept.is_empty());
    }
}
