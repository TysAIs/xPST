//! The Rumble destination: partner API POST when keyed, honest manual handoff
//! otherwise.
//!
//! # The two paths
//!
//! * **`api`** — an `api_key` is configured. One `multipart/form-data` POST to
//!   `api_url` with `Authorization: Bearer <api_key>`, the text fields `title`,
//!   `description`, `visibility`, and the file part `video` (`video/mp4`). The
//!   response's `id` / `video_id` / `slug` is the post id; `url` / `video_url`
//!   is the post URL, else `https://rumble.com/v{post_id}.html`. A response
//!   with no usable id is `RUMBLE_UPLOAD_UNVERIFIED` (not retryable, never a
//!   fake success); a transport error or a non-2xx answer is
//!   `RUMBLE_UPLOAD_ERROR` (retryable).
//! * **`manual_handoff`** — no API key. The rendition is copied into
//!   `manual_handoff_dir`, a `<stem>.md` caption sidecar and a
//!   `<stem>.handoff.json` record are written, and the outcome is
//!   `success = false`, `RUMBLE_MANUAL_HANDOFF`, not retryable, with the record
//!   in `metadata["manual_handoff"]`. A handoff is not a publication.
//!
//! # Recorded divergences from the Python reference
//!
//! * **No 1 GB default size check.** Python's `RumbleUploader.upload` calls the
//!   base class's `_validate_video`, which enforces a 1 GB default that Rumble
//!   never declared (`VideoEnvelope.max_bytes` is `None`). This crate follows
//!   the declared envelope and refuses nothing on size.
//! * **A missing or empty file is a coded refusal, not an exception.** Python
//!   raises `FileNotFoundError` / `ValueError`; this crate refuses at preflight
//!   with `RUMBLE_MEDIA_NOT_FOUND` / `RUMBLE_MEDIA_EMPTY`.
//! * **A non-2xx answer is `RUMBLE_UPLOAD_ERROR: HTTP <status> from <url>`.**
//!   Python lets `httpx` raise and reports `httpx`'s own sentence; the code and
//!   the retryable flag are the same.
//! * **An export failure carries the OS error in Rust's spelling.** Python
//!   writes `[Errno 20] Not a directory: '<path>'`; this crate writes the
//!   `std::io::Error` text. The code, the directory and the retryable flag are
//!   the same.

use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use xpst_provider::contract::DeleteReport;

use crate::error::{
    PublishOutcome, Refusal, INTEGRATION_UNCERTAIN, MODE_API, MODE_MANUAL_HANDOFF,
    RUMBLE_HANDOFF_CODE, RUMBLE_UPLOAD_CODE, RUMBLE_UPLOAD_UNVERIFIED_CODE,
};
use crate::limits;
use crate::media::{MediaMeasurements, MediaSource};
use crate::pyrepr;
use crate::transport::{HttpRequest, MultipartFile, Transport};

/// The partner endpoint the Python reference defaults to.
///
/// Mirrors `RumbleAccountConfig.api_url` in `src/xpst/config.py`. Rumble issues
/// the endpoint per partner, so it is configurable.
pub const DEFAULT_API_URL: &str = "https://rumble.com/-/api/v1/media";

/// The handoff directory the Python reference defaults to.
///
/// Mirrors `RumbleAccountConfig.manual_handoff_dir` in `src/xpst/config.py`.
pub const DEFAULT_HANDOFF_DIR: &str = "~/.xpst/rumble-handoff";

/// The page a person uploads a handoff at.
///
/// Mirrors `RumbleAccountConfig.upload_page_url` in `src/xpst/config.py`.
pub const DEFAULT_UPLOAD_PAGE_URL: &str = "https://rumble.com/upload.php";

/// Flipped to `true` only after one live upload has been confirmed on Rumble.
///
/// Until then the manifest says `verified_live: false` and the capability
/// registry says `integration_uncertain`.
pub const LIVE_VERIFIED: bool = false;

/// The metadata key that carries the handoff record.
pub const MANUAL_HANDOFF_METADATA_KEY: &str = "manual_handoff";

/// The UI-facing sentence for a pending delete.
///
/// Mirrors `delete_ui_message(DeleteOutcome.PENDING, "rumble")` in
/// `src/xpst/platforms/base.py`.
pub const DELETE_PENDING_MESSAGE: &str = "Delete pending on rumble - remove manually";

/// The detail sentence a pending delete carries.
///
/// Mirrors `RumbleUploader.delete` in `src/xpst/platforms/rumble.py`.
pub const DELETE_PENDING_DETAIL: &str =
    "Rumble delete is a manual action in the Rumble Studio; xPST does not remove it.";

/// Which path this destination would use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A partner API key is configured: the rendition is POSTed.
    Api,
    /// No API key: the rendition is exported for a manual upload.
    ManualHandoff,
}

impl Mode {
    /// The stable machine spelling (`api` / `manual_handoff`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Api => MODE_API,
            Self::ManualHandoff => MODE_MANUAL_HANDOFF,
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The Rumble account settings this crate reads.
///
/// Mirrors `RumbleAccountConfig` in `src/xpst/config.py`. The normalisation is
/// the Python properties' own: `api_key` and `api_url` are stripped,
/// `manual_handoff_dir` falls back to the default when empty and expands a
/// leading `~`, and `upload_page_url` falls back to the default when empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RumbleConfig {
    pub api_key: String,
    pub api_url: String,
    pub manual_handoff_dir: String,
    pub upload_page_url: String,
}

impl Default for RumbleConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            api_url: DEFAULT_API_URL.to_string(),
            manual_handoff_dir: expand_home(DEFAULT_HANDOFF_DIR),
            upload_page_url: DEFAULT_UPLOAD_PAGE_URL.to_string(),
        }
    }
}

impl RumbleConfig {
    /// Build a config from raw account fields, normalising as the Python
    /// properties do.
    #[must_use]
    pub fn from_fields(
        api_key: impl Into<String>,
        api_url: impl Into<String>,
        manual_handoff_dir: impl Into<String>,
        upload_page_url: impl Into<String>,
    ) -> Self {
        let api_key = api_key.into().trim().to_string();
        let api_url = api_url.into().trim().to_string();
        let handoff = manual_handoff_dir.into();
        let handoff = if handoff.is_empty() {
            DEFAULT_HANDOFF_DIR.to_string()
        } else {
            handoff
        };
        let upload_page = upload_page_url.into();
        let upload_page = if upload_page.is_empty() {
            DEFAULT_UPLOAD_PAGE_URL.to_string()
        } else {
            upload_page
        };
        Self {
            api_key,
            api_url,
            manual_handoff_dir: expand_home(&handoff),
            upload_page_url: upload_page,
        }
    }

    /// The path the handoff directory resolves to.
    #[must_use]
    pub fn handoff_dir(&self) -> PathBuf {
        PathBuf::from(&self.manual_handoff_dir)
    }

    /// `api` when a key is configured, else `manual_handoff`.
    #[must_use]
    pub fn mode(&self) -> Mode {
        if self.api_key.is_empty() {
            Mode::ManualHandoff
        } else {
            Mode::Api
        }
    }
}

/// Expand a leading `~/` against `$HOME`, as Python's `Path.expanduser()` does
/// for the default handoff directory.
fn expand_home(path: &str) -> String {
    xpst_config::expand_home(path)
}

/// What the caller wants published to Rumble.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishRequest {
    /// The video file. A public URL is refused at preflight.
    pub source: MediaSource,
    /// The caption. Its first line is the title (cut to 100 characters); the
    /// remainder is the description.
    pub caption: String,
    /// The requested visibility (`public` / `unlisted` / `private`), or `None`.
    /// Sent verbatim on the API path (default `public`); the handoff path does
    /// not publish at all.
    pub visibility: Option<String>,
    /// What the caller measured. Absent measurements are not enforced.
    pub measurements: MediaMeasurements,
}

impl PublishRequest {
    /// A request with no visibility preference.
    #[must_use]
    pub fn new(source: MediaSource, caption: impl Into<String>) -> Self {
        Self {
            source,
            caption: caption.into(),
            visibility: None,
            measurements: MediaMeasurements::default(),
        }
    }

    /// Set the requested visibility.
    #[must_use]
    pub fn with_visibility(mut self, visibility: impl Into<String>) -> Self {
        self.visibility = Some(visibility.into());
        self
    }

    /// Set the measurements.
    #[must_use]
    pub fn with_measurements(mut self, measurements: MediaMeasurements) -> Self {
        self.measurements = measurements;
        self
    }
}

/// The record a handoff writes to `<stem>.handoff.json` and carries in
/// `metadata["manual_handoff"]`.
///
/// Field order is the Python dict literal's: `video`, `caption_file`,
/// `upload_page_url`, `title`, `integration`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffRecord {
    pub video: String,
    pub caption_file: String,
    pub upload_page_url: String,
    pub title: String,
    pub integration: &'static str,
}

impl HandoffRecord {
    /// The record as an insertion-ordered JSON object.
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("video".to_string(), Value::String(self.video.clone()));
        map.insert(
            "caption_file".to_string(),
            Value::String(self.caption_file.clone()),
        );
        map.insert(
            "upload_page_url".to_string(),
            Value::String(self.upload_page_url.clone()),
        );
        map.insert("title".to_string(), Value::String(self.title.clone()));
        map.insert(
            "integration".to_string(),
            Value::String(self.integration.to_string()),
        );
        Value::Object(map)
    }

    /// The record as the file's bytes: `json.dumps(record, indent=2) + "\n"`.
    #[must_use]
    pub fn to_file_text(&self) -> String {
        let mut text = xpst_config::python_style_json_pretty(&self.to_value())
            .unwrap_or_else(|_| "{}".to_string());
        text.push('\n');
        text
    }
}

/// The health details, in the Python dict's key order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthDetails {
    pub integration: &'static str,
    pub mode: Mode,
    pub verified_live: bool,
    pub manual_handoff_dir: String,
    pub upload_page_url: String,
}

impl HealthDetails {
    /// The details as an insertion-ordered JSON object.
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "integration".to_string(),
            Value::String(self.integration.to_string()),
        );
        map.insert(
            "mode".to_string(),
            Value::String(self.mode.as_str().to_string()),
        );
        map.insert("verified_live".to_string(), Value::Bool(self.verified_live));
        map.insert(
            "manual_handoff_dir".to_string(),
            Value::String(self.manual_handoff_dir.clone()),
        );
        map.insert(
            "upload_page_url".to_string(),
            Value::String(self.upload_page_url.clone()),
        );
        Value::Object(map)
    }
}

/// The health document: which path this destination would use, without a
/// network call.
///
/// A manual handoff is a usable operating mode, not a fault, so `authenticated`
/// and `session_valid` are both `true` on either path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Health {
    pub platform: &'static str,
    pub authenticated: bool,
    pub session_valid: bool,
    pub error: Option<String>,
    pub details: HealthDetails,
}

/// The sequence itself.
///
/// Holds a shared reference to the transport, so one publisher can be used from
/// several tasks and every method takes `&self`.
pub struct Publisher<'a, T: Transport> {
    transport: &'a T,
    config: RumbleConfig,
}

impl<'a, T: Transport> Publisher<'a, T> {
    pub fn new(transport: &'a T, config: RumbleConfig) -> Self {
        Self { transport, config }
    }

    /// The configured path: `api` when a key is set, else `manual_handoff`.
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.config.mode()
    }

    /// Everything that can be decided without a request.
    ///
    /// Public so the preflight surfaces can answer "would this publish?" with
    /// the same code path the publisher uses. A `Refusal` here guarantees no
    /// request was made and no file was written.
    pub fn preflight(&self, request: &PublishRequest) -> Result<(), Refusal> {
        if let Some(refusal) = limits::media_missing_violation(&request.source) {
            return Err(refusal);
        }
        if let Some(refusal) = limits::public_url_violation(&request.source) {
            return Err(refusal);
        }
        if let Some(path) = request.source.local_path() {
            if let Ok(metadata) = std::fs::metadata(path) {
                if metadata.len() == 0 {
                    return Err(Refusal::new(
                        "RUMBLE_MEDIA_EMPTY",
                        "RUMBLE_MEDIA_EMPTY: the video file is empty; there is nothing to upload.",
                    ));
                }
            }
        }
        if let Some(refusal) =
            limits::video_violation(request.source.local_path(), &request.measurements)
        {
            return Err(refusal);
        }
        Ok(())
    }

    /// Publish (or hand off) one long-form rendition.
    ///
    /// `Ok(outcome)` is the Python `UploadResult` shape: `success = true` only
    /// for an acknowledged API upload; a handoff is `success = false` with
    /// `RUMBLE_MANUAL_HANDOFF` and the exported paths in
    /// `metadata["manual_handoff"]`. `Err(refusal)` is a local refusal before
    /// anything was sent or written.
    pub async fn publish(&self, request: PublishRequest) -> Result<PublishOutcome, Refusal> {
        self.preflight(&request)?;
        let (title, description) = limits::split_caption(&request.caption);

        if self.config.mode() == Mode::ManualHandoff {
            let video_path = request
                .source
                .local_path()
                .expect("preflight refuses a non-local source");
            return Ok(self.hand_off(video_path, &request.caption, &title, &description));
        }

        let visibility = request
            .visibility
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or("public");
        let bytes = match &request.source {
            MediaSource::LocalFile(path) => std::fs::read(path).map_err(|error| {
                Refusal::new(
                    "RUMBLE_MEDIA_NOT_FOUND",
                    format!(
                        "RUMBLE_MEDIA_NOT_FOUND: no such file: {} ({error})",
                        path.display()
                    ),
                )
            })?,
            MediaSource::PublicUrl(_) => {
                return Err(Refusal::new(
                    "rumble.media.needs_local_file",
                    "Rumble cannot take a video from a URL: the partner upload takes the \
                     rendition's bytes as a multipart part.",
                ))
            }
        };
        let file_name = request.source.local_path().map_or_else(
            || "video.mp4".to_string(),
            |path| {
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                )
            },
        );
        let mut http_request = HttpRequest::post_multipart(
            self.config.api_url.clone(),
            vec![
                ("title".to_string(), title.clone()),
                ("description".to_string(), description),
                ("visibility".to_string(), visibility.to_string()),
            ],
            MultipartFile {
                field: "video".to_string(),
                file_name,
                content_type: "video/mp4".to_string(),
                bytes,
            },
        );
        http_request.headers.push((
            "Authorization".to_string(),
            format!("Bearer {}", self.config.api_key),
        ));

        let response = match self.transport.send(&http_request).await {
            Ok(response) => response,
            Err(error) => {
                return Ok(self.upload_error(&xpst_core::errors::truncate_error(&error.message)));
            }
        };
        if !response.is_success() {
            return Ok(self.upload_error(&format!(
                "HTTP {} from {}",
                response.status, self.config.api_url
            )));
        }
        let payload: Value = match serde_json::from_str(&response.body) {
            Ok(value) => value,
            Err(error) => {
                return Ok(self.upload_error(&format!(
                    "response was not JSON ({error}): {}",
                    xpst_core::errors::truncate_error(&response.body)
                )));
            }
        };

        let post_id = first_truthy(&payload, &["id", "video_id", "slug"]);
        let usable = match &post_id {
            Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        };
        let Some(post_id) = usable else {
            return Ok(PublishOutcome {
                success: false,
                post_id: None,
                post_url: None,
                error: Some(format!(
                    "{RUMBLE_UPLOAD_UNVERIFIED_CODE}: response had no video id ({})",
                    pyrepr::repr(&payload)
                )),
                retryable: Some(false),
                metadata: api_metadata(None),
            });
        };

        let url = first_truthy(&payload, &["url", "video_url"])
            .map(|value| pyrepr::str_value(&value))
            .unwrap_or_else(|| format!("https://rumble.com/v{post_id}.html"));

        Ok(PublishOutcome {
            success: true,
            post_id: Some(post_id.trim().to_string()),
            post_url: Some(url),
            error: None,
            retryable: None,
            metadata: api_metadata(Some(payload)),
        })
    }

    /// Report which path this destination would use, without a network call.
    #[must_use]
    pub fn health(&self) -> Health {
        Health {
            platform: limits::PLATFORM,
            authenticated: true,
            session_valid: true,
            error: None,
            details: HealthDetails {
                integration: INTEGRATION_UNCERTAIN,
                mode: self.config.mode(),
                verified_live: LIVE_VERIFIED,
                manual_handoff_dir: self.config.manual_handoff_dir.clone(),
                upload_page_url: self.config.upload_page_url.clone(),
            },
        }
    }

    /// Rumble's partner API exposes no delete in the contract xPST relies on.
    ///
    /// Reported as `PENDING` (a manual action in Rumble Studio), not pretended
    /// deleted — the same honesty the upload path owes.
    #[must_use]
    pub fn delete(&self, post_id: &str) -> DeleteReport {
        DeleteReport::pending(post_id, DELETE_PENDING_DETAIL)
    }

    /// The `RUMBLE_UPLOAD_ERROR` outcome for a failed partner call.
    fn upload_error(&self, detail: &str) -> PublishOutcome {
        PublishOutcome {
            success: false,
            post_id: None,
            post_url: None,
            error: Some(format!("{RUMBLE_UPLOAD_CODE}: {detail}")),
            retryable: Some(true),
            metadata: api_metadata(None),
        }
    }

    /// Export the rendition + a caption sidecar and report the handoff.
    fn hand_off(
        &self,
        video_path: &Path,
        caption: &str,
        title: &str,
        description: &str,
    ) -> PublishOutcome {
        let target_dir = self.config.handoff_dir();
        match self.export_handoff(&target_dir, video_path, title, description, caption) {
            Ok((exported, sidecar, record)) => {
                let sidecar_name = sidecar.file_name().map_or_else(
                    || sidecar.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                );
                let mut metadata = Map::new();
                metadata.insert(
                    "integration".to_string(),
                    Value::String(INTEGRATION_UNCERTAIN.to_string()),
                );
                metadata.insert(
                    "mode".to_string(),
                    Value::String(MODE_MANUAL_HANDOFF.to_string()),
                );
                metadata.insert(MANUAL_HANDOFF_METADATA_KEY.to_string(), record.to_value());
                PublishOutcome {
                    success: false,
                    post_id: None,
                    post_url: None,
                    error: Some(format!(
                        "{RUMBLE_HANDOFF_CODE}: no Rumble API key configured, so nothing was \
                         uploaded. The rendition was exported to {} with a caption file \
                         ({sidecar_name}); upload it at {}, or set accounts.rumble.api_key to \
                         publish through the partner API.",
                        exported.display(),
                        self.config.upload_page_url
                    )),
                    retryable: Some(false),
                    metadata: Value::Object(metadata),
                }
            }
            Err(error) => {
                let mut metadata = Map::new();
                metadata.insert(
                    "integration".to_string(),
                    Value::String(INTEGRATION_UNCERTAIN.to_string()),
                );
                metadata.insert(
                    "mode".to_string(),
                    Value::String(MODE_MANUAL_HANDOFF.to_string()),
                );
                PublishOutcome {
                    success: false,
                    post_id: None,
                    post_url: None,
                    error: Some(format!(
                        "{RUMBLE_HANDOFF_CODE}: could not export the rendition to {}: {error}",
                        target_dir.display()
                    )),
                    retryable: Some(true),
                    metadata: Value::Object(metadata),
                }
            }
        }
    }

    /// Write the rendition, the caption sidecar and the handoff record.
    fn export_handoff(
        &self,
        target_dir: &Path,
        video_path: &Path,
        title: &str,
        description: &str,
        caption: &str,
    ) -> std::io::Result<(PathBuf, PathBuf, HandoffRecord)> {
        std::fs::create_dir_all(target_dir)?;
        let name = video_path.file_name().map_or_else(
            || "video".to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        let exported = target_dir.join(&name);
        if video_path.canonicalize().ok() != exported.canonicalize().ok() {
            std::fs::copy(video_path, &exported)?;
        }
        let sidecar = target_dir.join(python_with_suffix_md(&name));
        let sidecar_text = format!(
            "# {title}\n\n{description}\n\n---\nUpload to: {}\nCaption as given:\n\n{caption}\n",
            self.config.upload_page_url
        );
        std::fs::write(&sidecar, sidecar_text)?;
        let record = HandoffRecord {
            video: exported.display().to_string(),
            caption_file: sidecar.display().to_string(),
            upload_page_url: self.config.upload_page_url.clone(),
            title: title.to_string(),
            integration: INTEGRATION_UNCERTAIN,
        };
        let record_path = target_dir.join(format!("{}.handoff.json", python_stem(&name)));
        std::fs::write(&record_path, record.to_file_text())?;
        Ok((exported, sidecar, record))
    }
}

/// The metadata object for an API-path outcome: `integration`, `mode`, and
/// `raw` when the provider answered with a payload.
fn api_metadata(raw: Option<Value>) -> Value {
    let mut map = Map::new();
    map.insert(
        "integration".to_string(),
        Value::String(INTEGRATION_UNCERTAIN.to_string()),
    );
    map.insert("mode".to_string(), Value::String(MODE_API.to_string()));
    if let Some(raw) = raw {
        map.insert("raw".to_string(), raw);
    }
    Value::Object(map)
}

/// Python's `payload.get(a) or payload.get(b) or …`: the first value that is
/// truthy in Python's sense (not `None`, `false`, `0`, `""`, `[]`, `{}`).
fn first_truthy(payload: &Value, keys: &[&str]) -> Option<Value> {
    for key in keys {
        let Some(value) = payload.get(*key) else {
            continue;
        };
        if is_truthy(value) {
            return Some(value.clone());
        }
    }
    None
}

/// Python truthiness for a JSON value.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python's `Path(name).with_suffix(".md").name`.
///
/// The suffix is the last `.`-prefixed run when the dot is not the first
/// character and something follows it; otherwise there is no suffix and `.md`
/// is appended. That is why `trailing.` becomes `trailing..md` and `.hidden`
/// becomes `.hidden.md`.
#[must_use]
pub fn python_with_suffix_md(name: &str) -> String {
    match python_suffix_start(name) {
        Some(dot) => format!("{}.md", &name[..dot]),
        None => format!("{name}.md"),
    }
}

/// Python's `Path(name).stem`.
#[must_use]
pub fn python_stem(name: &str) -> String {
    match python_suffix_start(name) {
        Some(dot) => name[..dot].to_string(),
        None => name.to_string(),
    }
}

/// The byte index of the suffix's dot, when the name has a suffix.
fn python_suffix_start(name: &str) -> Option<usize> {
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 >= name.len() {
        None
    } else {
        Some(dot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_normalises_like_the_python_properties() {
        let config = RumbleConfig::from_fields("  key  ", "  https://x/  ", "", "");
        assert_eq!(config.api_key, "key");
        assert_eq!(config.api_url, "https://x/");
        assert_eq!(config.upload_page_url, DEFAULT_UPLOAD_PAGE_URL);
        assert_eq!(config.mode(), Mode::Api);

        let config = RumbleConfig::from_fields("", "", "", "");
        assert_eq!(config.mode(), Mode::ManualHandoff);
        // `api_url` is stripped only — the Python property has no default
        // fallback; the default lives on the dataclass field.
        assert_eq!(config.api_url, "");
        assert!(config.manual_handoff_dir.ends_with("/.xpst/rumble-handoff"));
        assert!(!config.manual_handoff_dir.starts_with('~'));
        assert_eq!(RumbleConfig::default().api_url, DEFAULT_API_URL);
    }

    #[test]
    fn the_handoff_record_renders_in_python_order_with_python_escaping() {
        let record = HandoffRecord {
            video: "/d/episode.mp4".to_string(),
            caption_file: "/d/episode.md".to_string(),
            upload_page_url: "https://rumble.com/upload.php".to_string(),
            title: "Tïtle \"q\" \\ \u{1}".to_string(),
            integration: INTEGRATION_UNCERTAIN,
        };
        let text = record.to_file_text();
        assert_eq!(
            text,
            "{\n  \"video\": \"/d/episode.mp4\",\n  \"caption_file\": \"/d/episode.md\",\n  \
             \"upload_page_url\": \"https://rumble.com/upload.php\",\n  \"title\": \
             \"T\\u00eftle \\\"q\\\" \\\\ \\u0001\",\n  \"integration\": \"integration_uncertain\"\n}\n"
        );
    }

    #[test]
    fn the_sidecar_name_follows_python_with_suffix() {
        assert_eq!(python_with_suffix_md("episode.mp4"), "episode.md");
        assert_eq!(python_with_suffix_md("a.b.mp4"), "a.b.md");
        assert_eq!(python_with_suffix_md("noext"), "noext.md");
        assert_eq!(python_with_suffix_md(".hidden"), ".hidden.md");
        assert_eq!(python_with_suffix_md("trailing."), "trailing..md");
        assert_eq!(python_with_suffix_md("x.MP4"), "x.md");
        assert_eq!(python_with_suffix_md("..mp4"), "..md");
        assert_eq!(python_with_suffix_md("a.b.c"), "a.b.md");
        assert_eq!(python_stem("trailing."), "trailing.");
        assert_eq!(python_stem(".hidden"), ".hidden");
        assert_eq!(python_stem("..mp4"), ".");
        assert_eq!(python_stem("episode.mp4"), "episode");
    }

    #[test]
    fn python_truthiness_decides_the_id_fallback() {
        let payload = serde_json::json!({"id": "", "video_id": "v2"});
        assert_eq!(
            first_truthy(&payload, &["id", "video_id", "slug"]),
            Some(Value::String("v2".to_string()))
        );
        let payload = serde_json::json!({"id": 0, "slug": "s"});
        assert_eq!(
            first_truthy(&payload, &["id", "video_id", "slug"]),
            Some(Value::String("s".to_string()))
        );
        let payload = serde_json::json!({"id": null});
        assert_eq!(first_truthy(&payload, &["id", "video_id", "slug"]), None);
    }
}
