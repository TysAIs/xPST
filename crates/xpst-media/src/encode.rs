//! The ffmpeg rendition runner: command builders, loudness normalisation,
//! two-pass, hardware fallback, atomic output and cached-encode validation.
//!
//! Ported from `xpst/utils/video.py` (`VideoProcessor`), `xpst/media/loudness.py`
//! (`build_loudnorm_filter`, `loudness_target`, `has_loudnorm`),
//! `xpst/media/pipeline.py` (`plan_transform`) and
//! `xpst/services/upload_service.py` (`_loudness_filter_for`,
//! `_cached_encode_is_valid`, `_encode_for_platform`).
//!
//! The *decision* is `xpst_core::preflight::TransformPlan`; this module is the
//! execution layer that turns a plan plus an [`EncodingProfile`] into ffmpeg
//! child processes. Every command line, filter string and error sentence is
//! pinned against a capture of the shipped Python engine
//! (`tests/fixtures/encode_argv.json`), never hand-transcribed.
//!
//! **Optional when ffmpeg is absent.** [`execute_plan_optional`] degrades to
//! passthrough (the source path, unchanged) when no runner is available, so a
//! machine without ffmpeg never blocks an upload.
//!
//! **Atomic output.** Every encode and remux writes to a unique temp sibling
//! and renames into place only after the output is non-empty; a failed or
//! killed encode never leaves a corrupt file at the cacheable path.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use xpst_config::Value as ConfigValue;
use xpst_core::preflight::TransformPlan;

use crate::loudness::{self, Loudness, LRA_TARGET, TRUE_PEAK_TARGET};
use crate::specs::{self, Probe};

/// Hardware H.264 encoders probed via `ffmpeg -encoders`, in preference order.
pub const HW_ENCODER_CANDIDATES: [&str; 4] =
    ["h264_videotoolbox", "h264_nvenc", "h264_qsv", "h264_vaapi"];

/// Environment variable that overrides the encoder choice.
pub const HW_ENCODER_ENV_VAR: &str = "XPST_HW_ENCODER";

/// HDR transfer characteristics that must be tone-mapped before an SDR encode.
const HDR_TRANSFERS: [&str; 2] = ["smpte2084", "arib-std-b67"];

/// SDR conversion chain applied after the platform scale filter.
const HDR_TONEMAP_CHAIN: &str = "zscale=t=linear:npl=100,format=gbrpf32le,tonemap=hable:desat=0,zscale=p=bt709:t=bt709:m=bt709:r=tv";

/// An encoded output smaller than this is treated as empty/truncated.
pub const MIN_OUTPUT_BYTES: u64 = 1000;

/// The fields `EncodingConfig` carries, in the order the model declares them.
const ENCODING_FIELDS: [&str; 14] = [
    "resolution",
    "crf",
    "bitrate",
    "maxrate",
    "bufsize",
    "profile",
    "level",
    "gop",
    "fps",
    "color",
    "pix_fmt",
    "passthrough",
    "two_pass",
    "hw_encoder",
];

/// One platform's encoding profile (`config.video.encoding_<platform>`).
///
/// Every field is optional because Python's `EncodingConfig` defaults them to
/// `None`; the builders apply the shipped fallbacks (`resolution or 1920`,
/// `crf or 20`, …) exactly where the Python code does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodingProfile {
    pub resolution: Option<i64>,
    pub crf: Option<i64>,
    pub bitrate: Option<String>,
    pub maxrate: Option<String>,
    pub bufsize: Option<String>,
    pub profile: Option<String>,
    pub level: Option<String>,
    pub gop: Option<i64>,
    pub fps: Option<i64>,
    pub color: Option<String>,
    pub pix_fmt: Option<String>,
    pub passthrough: bool,
    pub two_pass: bool,
    pub hw_encoder: Option<String>,
}

impl Default for EncodingProfile {
    fn default() -> Self {
        Self {
            resolution: None,
            crf: None,
            bitrate: None,
            maxrate: None,
            bufsize: None,
            profile: None,
            level: None,
            gop: None,
            fps: None,
            color: Some("bt709".to_owned()),
            pix_fmt: Some("yuv420p".to_owned()),
            passthrough: false,
            two_pass: false,
            hw_encoder: None,
        }
    }
}

/// The profile key the **upload service** reads for a platform.
///
/// `upload_service._encoding_config`: `threads` and `facebook` share
/// Instagram's profile, the four real profiles map to themselves, and any
/// other platform is a `ValueError` (`Unknown platform: <p>`).
///
/// This is NOT the preflight mapping — see [`preflight_profile_for_platform`].
#[must_use]
pub fn profile_key(platform: &str) -> Option<&'static str> {
    match platform {
        "youtube" => Some("youtube"),
        "instagram" | "threads" | "facebook" => Some("instagram"),
        "x" => Some("x"),
        "tiktok" => Some("tiktok"),
        _ => None,
    }
}

/// The shipped `DEFAULT_CONFIG` profile for one key, from the captured model.
#[must_use]
pub fn shipped_profile(key: &str) -> Option<EncodingProfile> {
    static MODEL: OnceLock<Option<serde_json::Value>> = OnceLock::new();
    let model = MODEL
        .get_or_init(|| serde_json::from_str(xpst_config::PYTHON_CONFIG_MODEL).ok())
        .as_ref()?;
    let block = model
        .get("model")?
        .get("video")?
        .get(format!("encoding_{key}"))?;
    let value = xpst_config::output::from_json(block);
    Some(read_profile(&value))
}

/// `upload_service._encoding_config()`: the platform's profile from a raw
/// config document.
///
/// Mirrors Python's `_merge_config`: the shipped preset is the base, and a
/// non-empty `video.encoding.<key>` block REPLACES it with the dataclass
/// defaults overlaid by the file's known fields (a partial block therefore
/// falls back to `None`, not to the shipped preset).
///
/// This is the **upload-service** mapping (`facebook` → Instagram, unknown →
/// `UnknownPlatform`). The preflight uses a different function — see
/// [`preflight_profile_for_platform`].
pub fn profile_for_platform(
    document: &ConfigValue,
    platform: &str,
) -> Result<EncodingProfile, EncodeError> {
    let key =
        profile_key(platform).ok_or_else(|| EncodeError::UnknownPlatform(platform.to_owned()))?;
    Ok(profile_for_key(document, key))
}

/// `post_preflight._encoding_config()`: the profile the **preflight** reads.
///
/// Python's preflight mapping is not the upload-service one:
///
/// ```python
/// profile = "instagram" if platform == "threads" else platform
/// encoding = getattr(config.video, f"encoding_{profile}", None)
/// if encoding is None:
///     return EncodingConfig()      # all-None defaults, NOT instagram's profile
/// return encoding
/// ```
///
/// So `threads` shares Instagram's profile, the four real profiles map to
/// themselves, and every other destination (`facebook`, `rumble`, `bluesky`,
/// an unknown name) gets an empty `EncodingConfig()` — no maxrate, no crf, no
/// gop — rather than Instagram's or an error. The compliance probe still keys
/// on Instagram for those platforms (`pipeline._compliance_platform`), which is
/// why a compliant file passes through there.
#[must_use]
pub fn preflight_profile_for_platform(document: &ConfigValue, platform: &str) -> EncodingProfile {
    let key = if platform == "threads" {
        "instagram"
    } else {
        platform
    };
    match key {
        "youtube" | "instagram" | "x" | "tiktok" => profile_for_key(document, key),
        _ => EncodingProfile::default(),
    }
}

/// The profile for one of the four real keys, from the shipped preset plus the
/// file's `video.encoding.<key>` block.
fn profile_for_key(document: &ConfigValue, key: &str) -> EncodingProfile {
    let mut profile = shipped_profile(key).unwrap_or_default();
    if let Some(block) = document
        .get("video")
        .and_then(|video| video.get("encoding"))
        .and_then(|encoding| encoding.get(key))
    {
        if block
            .as_mapping()
            .is_some_and(|mapping| !mapping.is_empty())
        {
            let mut merged = xpst_config::class_defaults(&format!("video.encoding_{key}"))
                .unwrap_or(ConfigValue::Null);
            if let (Some(target), Some(source)) = (merged.as_mapping_mut(), block.as_mapping()) {
                for (field, value) in source.iter() {
                    if let Some(name) = field.as_str() {
                        if ENCODING_FIELDS.contains(&name) {
                            target.insert(ConfigValue::String(name.to_owned()), value.clone());
                        }
                    }
                }
            }
            profile = read_profile(&merged);
        }
    }
    profile
}

impl EncodingProfile {
    /// Read a profile from a config block (`video.encoding.<key>` or a
    /// `repr_defaults` block), applying Python's `str()`/`int()` coercions.
    #[must_use]
    pub fn from_value(block: &ConfigValue) -> Self {
        read_profile(block)
    }
}

fn read_profile(block: &ConfigValue) -> EncodingProfile {
    let get = |key: &str| block.get(key);
    let text_or_default = |key: &str, default: &str| match get(key) {
        None => Some(default.to_owned()),
        Some(value) => scalar_text(value),
    };
    EncodingProfile {
        resolution: get("resolution").and_then(scalar_int),
        crf: get("crf").and_then(scalar_int),
        bitrate: get("bitrate").and_then(scalar_text),
        maxrate: get("maxrate").and_then(scalar_text),
        bufsize: get("bufsize").and_then(scalar_text),
        profile: get("profile").and_then(scalar_text),
        level: get("level").and_then(scalar_text),
        gop: get("gop").and_then(scalar_int),
        fps: get("fps").and_then(scalar_int),
        color: text_or_default("color", "bt709"),
        pix_fmt: text_or_default("pix_fmt", "yuv420p"),
        passthrough: get("passthrough").is_some_and(truthy),
        two_pass: get("two_pass").is_some_and(truthy),
        hw_encoder: get("hw_encoder").and_then(scalar_text),
    }
}

fn scalar_text(value: &ConfigValue) -> Option<String> {
    match value {
        ConfigValue::Null => None,
        ConfigValue::Bool(true) => Some("True".to_owned()),
        ConfigValue::Bool(false) => Some("False".to_owned()),
        ConfigValue::Number(number) => Some(number.to_string()),
        ConfigValue::NonFinite(kind) => Some(match kind {
            xpst_config::NonFinite::Infinity => "inf".to_owned(),
            xpst_config::NonFinite::NegInfinity => "-inf".to_owned(),
            xpst_config::NonFinite::Nan => "nan".to_owned(),
        }),
        ConfigValue::Timestamp(text) | ConfigValue::String(text) => Some(text.clone()),
        _ => None,
    }
}

fn scalar_int(value: &ConfigValue) -> Option<i64> {
    match value {
        ConfigValue::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        ConfigValue::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn truthy(value: &ConfigValue) -> bool {
    match value {
        ConfigValue::Null => false,
        ConfigValue::Bool(flag) => *flag,
        ConfigValue::Number(number) => number.as_f64().unwrap_or_default() != 0.0,
        ConfigValue::NonFinite(_) => true,
        ConfigValue::Timestamp(text) | ConfigValue::String(text) => !text.is_empty(),
        ConfigValue::Sequence(items) => !items.is_empty(),
        ConfigValue::Mapping(map) => !map.is_empty(),
    }
}

// ── Errors ──────────────────────────────────────────────────────────────────

/// A rendition failure, carrying the shipped engine's own sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    NoRealVideoStream { name: String },
    UnknownPlatform(String),
    HdrTonemapUnavailable { name: String, ffmpeg: String },
    FfmpegFailed { stderr: String },
    EmptyOutput { path: PathBuf },
    RemuxEmptyOutput { path: PathBuf },
    RemuxFailed { stderr: String },
    RemuxSpawn { message: String },
    Io { path: PathBuf, message: String },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRealVideoStream { name } => write!(
                f,
                "No real video stream in {name} (cover art / audio only) — refusing to fabricate video"
            ),
            Self::UnknownPlatform(platform) => write!(f, "Unknown platform: {platform}"),
            Self::HdrTonemapUnavailable { name, ffmpeg } => write!(
                f,
                "HDR source {name} cannot be converted safely: ffmpeg at '{ffmpeg}' lacks the zscale filter. Install an ffmpeg built with libzimg, or tone-map the source to SDR (bt.709) before uploading. (HDR_TONEMAP_UNAVAILABLE)"
            ),
            Self::FfmpegFailed { stderr } => write!(f, "FFmpeg encoding failed: {stderr}"),
            Self::EmptyOutput { path } => {
                write!(f, "Encoded video is empty or too small: {}", path.display())
            }
            Self::RemuxEmptyOutput { path } => {
                write!(f, "Remuxed video is empty or too small: {}", path.display())
            }
            Self::RemuxFailed { stderr } => write!(f, "Remux failed: {stderr}"),
            Self::RemuxSpawn { message } => write!(f, "Remux failed to run: {message}"),
            Self::Io { path, message } => write!(f, "{}: {message}", path.display()),
        }
    }
}

impl std::error::Error for EncodeError {}

// ── Pure helpers ────────────────────────────────────────────────────────────

/// `f"{value}"` for a float, including Python's `inf`/`-inf`/`nan` spellings.
#[must_use]
pub fn python_float(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf".to_owned()
        } else {
            "inf".to_owned()
        };
    }
    xpst_config::float::json(value)
}

/// `build_scale_filter()`: orientation-aware long-edge scaling.
#[must_use]
pub fn build_scale_filter(long_edge: i64, upscale: bool, flags: &str) -> String {
    let (w_target, h_target) = if upscale {
        (long_edge.to_string(), long_edge.to_string())
    } else {
        (
            format!("trunc(min({long_edge},iw)/2)*2"),
            format!("trunc(min({long_edge},ih)/2)*2"),
        )
    };
    let flag_part = if flags.is_empty() {
        String::new()
    } else {
        format!(":flags={flags}")
    };
    format!("scale=w='if(gt(a,1),{w_target},-2)':h='if(gt(a,1),-2,{h_target})'{flag_part}")
}

/// `double_rate()`: double an ffmpeg rate string (`3500k` → `7000k`).
///
/// A rate the shipped regex cannot parse is returned unchanged, as Python does.
/// A rate the regex matches but `float()` rejects (`1.2.3`) is also returned
/// unchanged here; Python raises `ValueError` on that input.
#[must_use]
pub fn double_rate(rate: &str) -> String {
    let trimmed = rate.trim();
    let bytes = trimmed.as_bytes();
    let mut index = 0;
    while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
        index += 1;
    }
    if index == 0 {
        return rate.to_owned();
    }
    let number = &trimmed[..index];
    let mut suffix_start = index;
    while suffix_start < bytes.len() && bytes[suffix_start].is_ascii_whitespace() {
        suffix_start += 1;
    }
    let suffix = &trimmed[suffix_start..];
    if suffix.len() > 1 || !suffix.chars().all(|c| matches!(c, 'k' | 'K' | 'm' | 'M')) {
        return rate.to_owned();
    }
    let Ok(value) = number.parse::<f64>() else {
        return rate.to_owned();
    };
    let doubled = value * 2.0;
    let rendered = if doubled.fract() == 0.0 {
        format!("{}", doubled as i64)
    } else {
        python_float(doubled)
    };
    format!("{rendered}{suffix}")
}

/// `_tiktok_gop()`: GOP = 2 × effective fps, rounded half-to-even.
#[must_use]
pub fn tiktok_gop(source_fps: Option<f64>, fps_cap: i64) -> i64 {
    let effective = match source_fps {
        Some(fps) if fps != 0.0 => fps.min(fps_cap as f64),
        _ => 30.0,
    };
    let rounded = (2.0 * effective).round_ties_even() as i64;
    rounded.max(1)
}

/// `_rate_to_bps()`: an ffmpeg rate string (`10M`, `3500k`) in bits per second.
#[must_use]
pub fn rate_to_bps(rate: &str) -> Option<i64> {
    let trimmed = rate.trim();
    let bytes = trimmed.as_bytes();
    let mut index = 0;
    while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
        index += 1;
    }
    if index == 0 {
        return None;
    }
    let number = &trimmed[..index];
    let mut suffix_start = index;
    while suffix_start < bytes.len() && bytes[suffix_start].is_ascii_whitespace() {
        suffix_start += 1;
    }
    let suffix = &trimmed[suffix_start..];
    if suffix.len() > 1 || !suffix.chars().all(|c| matches!(c, 'k' | 'K' | 'm' | 'M')) {
        return None;
    }
    let value = number.parse::<f64>().ok()?;
    let multiplier = match suffix.to_ascii_lowercase().as_str() {
        "k" => 1_000.0,
        "m" => 1_000_000.0,
        _ => 1.0,
    };
    Some((value * multiplier) as i64)
}

/// `_available_hw_encoders()`'s parser: hardware H.264 encoder names in
/// `ffmpeg -encoders` output.
#[must_use]
pub fn parse_encoders(stdout: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        let mut end = 0;
        for (index, character) in trimmed.char_indices() {
            if character.is_ascii_alphabetic() || character == '.' {
                end = index + character.len_utf8();
            } else {
                break;
            }
        }
        if end == 0 {
            continue;
        }
        let rest = &trimmed[end..];
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let name = rest.split_whitespace().next().unwrap_or("");
        if HW_ENCODER_CANDIDATES.contains(&name) {
            names.insert(name.to_owned());
        }
    }
    names
}

/// `_has_filter()`'s parser: filter names in `ffmpeg -filters` output.
///
/// Python's regex is `\s[a-zA-Z.]+\s+(\w+)\s+`; this scanner reproduces its
/// left-to-right match set (including the fact that a line's description words
/// can match when they sit between two whitespace runs).
#[must_use]
pub fn parse_filters(stdout: &str) -> HashSet<String> {
    let bytes = stdout.as_bytes();
    let mut names = HashSet::new();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_whitespace() {
            index += 1;
            continue;
        }
        let mut cursor = index + 1;
        let word_start = cursor;
        while cursor < bytes.len() && (bytes[cursor].is_ascii_alphabetic() || bytes[cursor] == b'.')
        {
            cursor += 1;
        }
        if cursor == word_start {
            index += 1;
            continue;
        }
        let ws_start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor == ws_start {
            index += 1;
            continue;
        }
        let name_start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] == b'_')
        {
            cursor += 1;
        }
        let name_end = cursor;
        if name_end == name_start {
            index += 1;
            continue;
        }
        let ws2_start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor == ws2_start {
            index += 1;
            continue;
        }
        names.insert(stdout[name_start..name_end].to_owned());
        index = cursor;
    }
    names
}

/// `resolve_encoder()`'s decision, given the available encoders.
#[must_use]
pub fn resolve_encoder_choice(
    available: &HashSet<String>,
    is_macos: bool,
    env: Option<&str>,
    config_hw: Option<&str>,
) -> String {
    let override_value = env
        .filter(|value| !value.is_empty())
        .or(config_hw.filter(|value| !value.is_empty()))
        .unwrap_or("")
        .trim();
    if !override_value.is_empty() {
        let lower = override_value.to_ascii_lowercase();
        if matches!(lower.as_str(), "libx264" | "none" | "software" | "cpu") {
            return "libx264".to_owned();
        }
        if HW_ENCODER_CANDIDATES.contains(&override_value) && available.contains(override_value) {
            return override_value.to_owned();
        }
    }
    let ordered: [&str; 4] = if is_macos {
        ["h264_videotoolbox", "h264_nvenc", "h264_qsv", "h264_vaapi"]
    } else {
        ["h264_nvenc", "h264_qsv", "h264_vaapi", "h264_videotoolbox"]
    };
    for name in ordered {
        if available.contains(name) {
            return name.to_owned();
        }
    }
    "libx264".to_owned()
}

/// `loudness_target()`: integrated-loudness target (LUFS) for a platform.
#[must_use]
pub fn loudness_target(platform: &str) -> f64 {
    match platform {
        "x" => -16.0,
        _ => -14.0,
    }
}

/// `build_loudnorm_filter()`: the linear-mode second-pass filter.
#[must_use]
pub fn build_loudnorm_filter(
    measured: &Loudness,
    target_i: f64,
    target_tp: f64,
    lra: f64,
) -> String {
    format!(
        "loudnorm=I={}:TP={}:LRA={}:measured_I={}:measured_TP={}:measured_LRA={}:measured_thresh={}:linear=true",
        python_float(target_i),
        python_float(target_tp),
        python_float(lra),
        python_float(measured.input_i),
        python_float(measured.input_tp),
        python_float(measured.input_lra),
        python_float(measured.input_thresh),
    )
}

/// `_inject_audio_filter()`: insert `-af` before the output path.
#[must_use]
pub fn inject_audio_filter(cmd: &[String], audio_filter: &str) -> Vec<String> {
    if cmd.is_empty() {
        return Vec::new();
    }
    let mut out = cmd[..cmd.len() - 1].to_vec();
    out.push("-af".to_owned());
    out.push(audio_filter.to_owned());
    out.push(cmd[cmd.len() - 1].clone());
    out
}

/// `_inject_hdr_tonemap()`: insert the HDR→SDR chain into `-vf`.
#[must_use]
pub fn inject_hdr_tonemap(cmd: &[String]) -> Vec<String> {
    let Some(index) = cmd.iter().position(|arg| arg == "-vf") else {
        return cmd.to_vec();
    };
    let mut out = cmd.to_vec();
    if let Some(filter) = out.get(index + 1) {
        let replacement =
            filter.replacen(",setsar=1,", &format!(",setsar=1,{HDR_TONEMAP_CHAIN},"), 1);
        out[index + 1] = replacement;
    }
    out
}

/// `_should_two_pass()`: two-pass only applies to bitrate-targeted libx264.
#[must_use]
pub fn should_two_pass(cmd: &[String], two_pass: bool) -> bool {
    if !two_pass {
        return false;
    }
    if !cmd.iter().any(|arg| arg == "-b:v") || !cmd.iter().any(|arg| arg == "-c:v") {
        return false;
    }
    let Some(index) = cmd.iter().position(|arg| arg == "-c:v") else {
        return false;
    };
    cmd.get(index + 1).is_some_and(|codec| codec == "libx264")
}

/// `_uses_hw_encoder()`: whether a command encodes with a hardware encoder.
#[must_use]
pub fn uses_hw_encoder(cmd: &[String]) -> bool {
    cmd.iter()
        .any(|arg| HW_ENCODER_CANDIDATES.contains(&arg.as_str()))
}

/// `_run_two_pass()`'s two command lines and the pass-log base path.
#[must_use]
pub fn two_pass_commands(cmd: &[String], tmp_output: &Path) -> (Vec<String>, Vec<String>, PathBuf) {
    let (stem, _) = python_stem_suffix(tmp_output);
    let parent = tmp_output.parent().unwrap_or_else(|| Path::new(""));
    let passlog_base = parent.join(format!("{stem}_passlog"));
    let base = passlog_base.to_string_lossy().to_string();
    let mut pass1 = cmd[..cmd.len().saturating_sub(1)].to_vec();
    pass1.extend(
        [
            "-pass",
            "1",
            "-passlogfile",
            &base,
            "-an",
            "-f",
            "null",
            "-",
        ]
        .iter()
        .map(|arg| (*arg).to_owned()),
    );
    let mut pass2 = cmd[..cmd.len().saturating_sub(1)].to_vec();
    pass2.extend(
        ["-pass", "2", "-passlogfile", &base]
            .iter()
            .map(|arg| (*arg).to_owned()),
    );
    if let Some(last) = cmd.last() {
        pass2.push(last.clone());
    }
    (pass1, pass2, passlog_base)
}

/// `remux_for_platform()`'s command line.
#[must_use]
pub fn remux_command(ffmpeg: &str, input: &Path, tmp_output: &Path) -> Vec<String> {
    vec![
        ffmpeg.to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        input.to_string_lossy().to_string(),
        "-map".to_owned(),
        "0:v:0".to_owned(),
        "-map".to_owned(),
        "0:a:0?".to_owned(),
        "-c".to_owned(),
        "copy".to_owned(),
        "-ignore_editlist".to_owned(),
        "1".to_owned(),
        "-movflags".to_owned(),
        "+faststart".to_owned(),
        "-sn".to_owned(),
        tmp_output.to_string_lossy().to_string(),
    ]
}

/// `_encoder_video_args()`: video codec args for the chosen encoder.
#[must_use]
pub fn encoder_video_args(
    encoder: &str,
    profile: &EncodingProfile,
    gop: i64,
    sw_preset: &str,
) -> Vec<String> {
    let profile_name = non_empty(profile.profile.as_deref()).unwrap_or("high");
    let maxrate = non_empty(profile.maxrate.as_deref()).unwrap_or("10M");
    let bufsize = non_empty(profile.bufsize.as_deref())
        .map(str::to_owned)
        .unwrap_or_else(|| double_rate(maxrate));
    if encoder == "libx264" {
        let crf = profile.crf.unwrap_or(20);
        let level = non_empty(profile.level.as_deref()).unwrap_or("4.0");
        vec![
            "-c:v".to_owned(),
            "libx264".to_owned(),
            "-preset".to_owned(),
            sw_preset.to_owned(),
            "-profile:v".to_owned(),
            profile_name.to_owned(),
            "-level:v".to_owned(),
            level.to_owned(),
            "-x264-params".to_owned(),
            format!("scenecut=0:open_gop=0:min-keyint={gop}:keyint={gop}:ref=4"),
            "-crf".to_owned(),
            crf.to_string(),
            "-maxrate".to_owned(),
            maxrate.to_owned(),
            "-bufsize".to_owned(),
            bufsize,
        ]
    } else {
        vec![
            "-c:v".to_owned(),
            encoder.to_owned(),
            "-b:v".to_owned(),
            maxrate.to_owned(),
            "-maxrate".to_owned(),
            maxrate.to_owned(),
            "-bufsize".to_owned(),
            bufsize,
            "-profile:v".to_owned(),
            profile_name.to_owned(),
            "-g".to_owned(),
            gop.to_string(),
            "-keyint_min".to_owned(),
            gop.to_string(),
        ]
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

/// `_build_instagram_cmd()`.
#[must_use]
pub fn build_instagram_cmd(
    ffmpeg: &str,
    input: &Path,
    output: &Path,
    profile: &EncodingProfile,
) -> Vec<String> {
    let resolution = profile
        .resolution
        .filter(|value| *value != 0)
        .unwrap_or(1920);
    let crf = profile.crf.filter(|value| *value != 0).unwrap_or(20);
    let maxrate = non_empty(profile.maxrate.as_deref()).unwrap_or("10M");
    let profile_name = non_empty(profile.profile.as_deref()).unwrap_or("high");
    let level = non_empty(profile.level.as_deref()).unwrap_or("4.0");
    let gop = profile.gop.filter(|value| *value != 0).unwrap_or(72);
    let fps_cap = profile.fps.filter(|value| *value != 0).unwrap_or(60);
    let color = non_empty(profile.color.as_deref()).unwrap_or("bt709");
    let pix_fmt = non_empty(profile.pix_fmt.as_deref()).unwrap_or("yuv420p");
    vec![
        ffmpeg.to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        input.to_string_lossy().to_string(),
        "-vf".to_owned(),
        format!(
            "{},setsar=1,format={pix_fmt}",
            build_scale_filter(resolution, false, "")
        ),
        "-c:v".to_owned(),
        "libx264".to_owned(),
        "-preset".to_owned(),
        "slow".to_owned(),
        "-profile:v".to_owned(),
        profile_name.to_owned(),
        "-level:v".to_owned(),
        level.to_owned(),
        "-x264-params".to_owned(),
        format!("scenecut=0:open_gop=0:min-keyint={gop}:keyint={gop}:ref=4"),
        "-crf".to_owned(),
        crf.to_string(),
        "-maxrate".to_owned(),
        maxrate.to_owned(),
        "-bufsize".to_owned(),
        double_rate(maxrate),
        "-color_primaries".to_owned(),
        color.to_owned(),
        "-color_trc".to_owned(),
        color.to_owned(),
        "-colorspace".to_owned(),
        color.to_owned(),
        "-fpsmax".to_owned(),
        fps_cap.to_string(),
        "-c:a".to_owned(),
        "aac".to_owned(),
        "-b:a".to_owned(),
        "256k".to_owned(),
        "-ar".to_owned(),
        "44100".to_owned(),
        "-movflags".to_owned(),
        "+faststart".to_owned(),
        "-sn".to_owned(),
        output.to_string_lossy().to_string(),
    ]
}

/// `_build_x_cmd()`.
#[must_use]
pub fn build_x_cmd(
    ffmpeg: &str,
    input: &Path,
    output: &Path,
    profile: &EncodingProfile,
) -> Vec<String> {
    let resolution = profile
        .resolution
        .filter(|value| *value != 0)
        .unwrap_or(1920);
    let bitrate = non_empty(profile.bitrate.as_deref()).unwrap_or("10M");
    let maxrate = non_empty(profile.maxrate.as_deref()).unwrap_or("12M");
    let profile_name = non_empty(profile.profile.as_deref()).unwrap_or("high");
    let level = non_empty(profile.level.as_deref()).unwrap_or("4.0");
    let gop = profile.gop.filter(|value| *value != 0).unwrap_or(90);
    let fps_cap = profile.fps.filter(|value| *value != 0).unwrap_or(60);
    let color = non_empty(profile.color.as_deref()).unwrap_or("bt709");
    let pix_fmt = non_empty(profile.pix_fmt.as_deref()).unwrap_or("yuv420p");
    vec![
        ffmpeg.to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        input.to_string_lossy().to_string(),
        "-vf".to_owned(),
        format!(
            "{},setsar=1,format={pix_fmt}",
            build_scale_filter(resolution, false, "lanczos")
        ),
        "-c:v".to_owned(),
        "libx264".to_owned(),
        "-preset".to_owned(),
        "slow".to_owned(),
        "-profile:v".to_owned(),
        profile_name.to_owned(),
        "-level:v".to_owned(),
        level.to_owned(),
        "-x264-params".to_owned(),
        format!("scenecut=0:open_gop=0:min-keyint={gop}:keyint={gop}:ref=4"),
        "-b:v".to_owned(),
        bitrate.to_owned(),
        "-maxrate".to_owned(),
        maxrate.to_owned(),
        "-bufsize".to_owned(),
        double_rate(maxrate),
        "-color_primaries".to_owned(),
        color.to_owned(),
        "-color_trc".to_owned(),
        color.to_owned(),
        "-colorspace".to_owned(),
        color.to_owned(),
        "-fpsmax".to_owned(),
        fps_cap.to_string(),
        "-c:a".to_owned(),
        "aac".to_owned(),
        "-b:a".to_owned(),
        "256k".to_owned(),
        "-ar".to_owned(),
        "44100".to_owned(),
        "-movflags".to_owned(),
        "+faststart".to_owned(),
        "-sn".to_owned(),
        output.to_string_lossy().to_string(),
    ]
}

/// `_build_youtube_cmd()`.
#[must_use]
pub fn build_youtube_cmd(
    ffmpeg: &str,
    input: &Path,
    output: &Path,
    profile: &EncodingProfile,
) -> Vec<String> {
    let resolution = profile
        .resolution
        .filter(|value| *value != 0)
        .unwrap_or(1920);
    let bitrate = non_empty(profile.bitrate.as_deref()).unwrap_or("8M");
    let maxrate = non_empty(profile.maxrate.as_deref()).unwrap_or("10M");
    let bufsize = non_empty(profile.bufsize.as_deref()).unwrap_or("12M");
    let profile_name = non_empty(profile.profile.as_deref()).unwrap_or("high");
    let gop = profile.gop.filter(|value| *value != 0).unwrap_or(15);
    let fps_cap = profile.fps.filter(|value| *value != 0).unwrap_or(60);
    let color = non_empty(profile.color.as_deref()).unwrap_or("bt709");
    let pix_fmt = non_empty(profile.pix_fmt.as_deref()).unwrap_or("yuv420p");
    vec![
        ffmpeg.to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        input.to_string_lossy().to_string(),
        "-vf".to_owned(),
        format!(
            "{},setsar=1,format={pix_fmt}",
            build_scale_filter(resolution, true, "lanczos")
        ),
        "-c:v".to_owned(),
        "libx264".to_owned(),
        "-preset".to_owned(),
        "slow".to_owned(),
        "-profile:v".to_owned(),
        profile_name.to_owned(),
        "-x264-params".to_owned(),
        format!("scenecut=0:open_gop=0:min-keyint={gop}:keyint={gop}:ref=4"),
        "-b:v".to_owned(),
        bitrate.to_owned(),
        "-maxrate".to_owned(),
        maxrate.to_owned(),
        "-bufsize".to_owned(),
        bufsize.to_owned(),
        "-color_primaries".to_owned(),
        color.to_owned(),
        "-color_trc".to_owned(),
        color.to_owned(),
        "-colorspace".to_owned(),
        color.to_owned(),
        "-fpsmax".to_owned(),
        fps_cap.to_string(),
        "-c:a".to_owned(),
        "aac".to_owned(),
        "-b:a".to_owned(),
        "256k".to_owned(),
        "-ar".to_owned(),
        "48000".to_owned(),
        "-movflags".to_owned(),
        "+faststart".to_owned(),
        "-sn".to_owned(),
        output.to_string_lossy().to_string(),
    ]
}

/// `_build_tiktok_cmd()`.
#[must_use]
pub fn build_tiktok_cmd(
    ffmpeg: &str,
    input: &Path,
    output: &Path,
    profile: &EncodingProfile,
    encoder: &str,
    sw_preset: &str,
    source_fps: Option<f64>,
) -> Vec<String> {
    let resolution = profile
        .resolution
        .filter(|value| *value != 0)
        .unwrap_or(1920);
    let fps_cap = profile.fps.filter(|value| *value != 0).unwrap_or(60);
    let color = non_empty(profile.color.as_deref()).unwrap_or("bt709");
    let pix_fmt = non_empty(profile.pix_fmt.as_deref()).unwrap_or("yuv420p");
    let gop = profile
        .gop
        .filter(|value| *value != 0)
        .unwrap_or_else(|| tiktok_gop(source_fps, fps_cap));
    let mut cmd = vec![
        ffmpeg.to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        input.to_string_lossy().to_string(),
        "-vf".to_owned(),
        format!(
            "{},setsar=1,format={pix_fmt}",
            build_scale_filter(resolution, false, "")
        ),
    ];
    cmd.extend(encoder_video_args(encoder, profile, gop, sw_preset));
    cmd.extend(
        [
            "-color_primaries",
            color,
            "-color_trc",
            color,
            "-colorspace",
            color,
            "-fpsmax",
            &fps_cap.to_string(),
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ar",
            "44100",
            "-movflags",
            "+faststart",
            "-sn",
        ]
        .iter()
        .map(|arg| (*arg).to_owned()),
    );
    cmd.push(output.to_string_lossy().to_string());
    cmd
}

/// `_run_encode_with_fallback()`'s libx264 retry commands (slow, then medium).
#[must_use]
pub fn fallback_commands(
    ffmpeg: &str,
    input: &Path,
    output: &Path,
    profile: &EncodingProfile,
    audio_filter: Option<&str>,
    source_fps: Option<f64>,
) -> Vec<Vec<String>> {
    ["slow", "medium"]
        .iter()
        .map(|preset| {
            let cmd = build_tiktok_cmd(
                ffmpeg, input, output, profile, "libx264", preset, source_fps,
            );
            match audio_filter {
                Some(filter) => inject_audio_filter(&cmd, filter),
                None => cmd,
            }
        })
        .collect()
}

// ── Path helpers ────────────────────────────────────────────────────────────

/// Python's `Path.stem` / `Path.suffix` pair.
fn python_stem_suffix(path: &Path) -> (String, String) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    if let Some(dot) = name.rfind('.') {
        if dot > 0 && dot < name.len() - 1 {
            return (name[..dot].to_owned(), name[dot..].to_owned());
        }
    }
    (name, String::new())
}

/// Python's `Path.stem`.
#[must_use]
pub fn python_stem(path: &Path) -> String {
    python_stem_suffix(path).0
}

/// Python's `Path.with_stem`.
#[must_use]
pub fn with_stem(path: &Path, new_stem: &str) -> PathBuf {
    let (_, suffix) = python_stem_suffix(path);
    path.with_file_name(format!("{new_stem}{suffix}"))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_token() -> String {
    let count = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ count.wrapping_mul(0x9e37_79b9);
    format!("{:08x}", (mixed & 0xffff_ffff) as u32)
}

/// The unique temp sibling an encode/remux writes before renaming into place.
fn temp_output_path(output: &Path) -> PathBuf {
    let name = file_name(output);
    let (_, suffix) = python_stem_suffix(output);
    let pid = std::process::id();
    output.with_file_name(format!("{name}.{pid}.{}.tmp{suffix}", unique_token()))
}

fn remove_file(path: &Path) {
    let _ = fs::remove_file(path);
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn tail_chars(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_owned();
    }
    text.chars().skip(count - limit).collect()
}

fn json_int(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

// ── The decision tree (moved from xpst-surface::preflight) ──────────────────

/// `_profile_summary()`.
#[must_use]
pub fn profile_summary(profile: &EncodingProfile) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(crf) = profile.crf {
        parts.push(format!("crf {crf}"));
    }
    if let Some(bitrate) = non_empty(profile.bitrate.as_deref()) {
        parts.push(format!("bitrate {bitrate}"));
    }
    if let Some(maxrate) = non_empty(profile.maxrate.as_deref()) {
        parts.push(format!("maxrate {maxrate}"));
    }
    parts.push(format!(
        "long edge {}",
        profile
            .resolution
            .filter(|value| *value != 0)
            .unwrap_or(1920)
    ));
    parts.push(format!(
        "fps cap {}",
        profile.fps.filter(|value| *value != 0).unwrap_or(60)
    ));
    parts.push(
        non_empty(profile.pix_fmt.as_deref())
            .unwrap_or("yuv420p")
            .to_owned(),
    );
    format!("H.264 {}", parts.join(", "))
}

/// `VideoProcessor.is_platform_compliant()`.
pub fn is_platform_compliant(
    input: &Path,
    platform: &str,
    profile: &EncodingProfile,
    probe: &dyn Fn(&Path) -> Result<Probe, String>,
) -> Result<(bool, String), String> {
    let check_platform = if matches!(platform, "youtube" | "instagram" | "x" | "tiktok") {
        platform
    } else {
        "instagram"
    };
    let info = probe(input)?;
    let video = specs::pick_video_stream(&info.streams);
    let audio = info
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("audio"));
    let Some(video) = video else {
        return Ok((
            false,
            "no real video stream (cover art or audio only)".to_owned(),
        ));
    };
    if video.codec_name.as_deref() != Some("h264") {
        return Ok((
            false,
            format!(
                "codec {} != h264",
                video.codec_name.as_deref().unwrap_or("None")
            ),
        ));
    }
    let pix_fmt = non_empty(profile.pix_fmt.as_deref()).unwrap_or("yuv420p");
    if video.pix_fmt.as_deref() != Some(pix_fmt) {
        return Ok((
            false,
            format!(
                "pix_fmt {} != {pix_fmt}",
                video.pix_fmt.as_deref().unwrap_or("None")
            ),
        ));
    }
    let width = json_int(video.width.as_ref());
    let height = json_int(video.height.as_ref());
    let long_edge_target = profile
        .resolution
        .filter(|value| *value != 0)
        .unwrap_or(1920);
    if width.max(height) > long_edge_target {
        return Ok((
            false,
            format!("long edge {} > {long_edge_target}", width.max(height)),
        ));
    }
    let fps_cap = profile.fps.filter(|value| *value != 0).unwrap_or(60);
    let fps = specs::parse_frame_rate(
        video
            .avg_frame_rate
            .as_deref()
            .or(video.r_frame_rate.as_deref())
            .unwrap_or(""),
    );
    if let Some(fps) = fps {
        if fps > fps_cap as f64 + 0.1 {
            return Ok((false, format!("fps {fps:.1} > cap {fps_cap}")));
        }
    }
    if let Some(maxrate) = non_empty(profile.maxrate.as_deref()) {
        let max_bps = rate_to_bps(maxrate);
        let bit_rate = {
            let from_stream = json_int(video.bit_rate.as_ref());
            if from_stream != 0 {
                from_stream
            } else {
                json_int(info.format.bit_rate.as_ref())
            }
        };
        if let Some(max_bps) = max_bps {
            if bit_rate as f64 > max_bps as f64 * 1.25 {
                return Ok((
                    false,
                    format!("bitrate {bit_rate} exceeds {maxrate} (+25% tolerance)"),
                ));
            }
        }
    }
    if let Some(audio) = audio {
        if audio.codec_name.as_deref() != Some("aac") {
            return Ok((
                false,
                format!(
                    "audio {} != aac",
                    audio.codec_name.as_deref().unwrap_or("None")
                ),
            ));
        }
    }
    Ok((
        true,
        format!("h264/{pix_fmt} {width}x{height} within {check_platform} profile"),
    ))
}

/// `plan_transform()`'s compliance check: `(compliant, reason)` or a probe error.
pub type ComplianceCheck<'a> =
    dyn Fn(&Path, &str, &EncodingProfile) -> Result<(bool, String), String> + 'a;

/// `plan_transform()`: passthrough vs remux vs transcode for one (file, platform).
pub fn plan_transform(
    input: &Path,
    platform: &str,
    profile: &EncodingProfile,
    probe: &dyn Fn(&Path) -> Result<Probe, String>,
) -> TransformPlan {
    plan_transform_with(input, platform, profile, &|path, platform, profile| {
        is_platform_compliant(path, platform, profile, probe)
    })
}

/// `plan_transform()` with the compliance verdict injected.
///
/// The decision tree is the same; only the probe is a parameter, so a test can
/// pin the decision against the shipped engine's captured verdicts without a
/// real ffprobe.
pub fn plan_transform_with(
    input: &Path,
    platform: &str,
    profile: &EncodingProfile,
    compliance: &ComplianceCheck<'_>,
) -> TransformPlan {
    let mut plan = TransformPlan::transcode(platform, "");
    plan.reasons.clear();

    if profile.passthrough {
        plan.action = "passthrough".to_owned();
        plan.reasons
            .push("passthrough configured in profile".to_owned());
        return plan;
    }

    let compliant = match compliance(input, platform, profile) {
        Ok(result) => result,
        Err(error) => {
            plan.reasons.push(format!(
                "compliance probe failed ({error}); defaulting to transcode"
            ));
            plan.probe_error = Some(error);
            plan.transcode_summary = Some(profile_summary(profile));
            return plan;
        }
    };
    let (ok, reason) = compliant;
    if !ok {
        plan.reasons
            .push(format!("streams violate profile: {reason}"));
        plan.transcode_summary = Some(profile_summary(profile));
        return plan;
    }
    plan.reasons
        .push(format!("streams satisfy profile ({reason})"));

    let suffix = specs::normalize_suffix(&input.to_string_lossy());
    if xpst_core::plan::NATIVE_CONTAINERS.contains(&suffix.as_str()) {
        plan.action = "passthrough".to_owned();
        plan.reasons
            .push(format!("container {suffix} natively accepted"));
        return plan;
    }
    plan.action = "remux".to_owned();
    plan.reasons.push(format!(
        "container {suffix} not natively accepted — stream-copy to MP4 (no re-encode)"
    ));
    let stem = python_stem(input);
    plan.remux_cmd = Some(vec![
        "ffmpeg".to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        input.to_string_lossy().to_string(),
        "-map".to_owned(),
        "0:v:0".to_owned(),
        "-map".to_owned(),
        "0:a:0?".to_owned(),
        "-c".to_owned(),
        "copy".to_owned(),
        "-ignore_editlist".to_owned(),
        "1".to_owned(),
        "-movflags".to_owned(),
        "+faststart".to_owned(),
        format!("<{stem}_mp4.mp4>"),
    ]);
    plan
}

// ── The runner ──────────────────────────────────────────────────────────────

/// `_loudness_filter_for()` with its probes injected.
///
/// Returns the linear-mode filter built from the measurement, the one-pass
/// dynamic fallback when the measurement failed, or `None` when the build has
/// no loudnorm filter, the file cannot be probed, or it carries no audio.
#[must_use]
pub fn loudness_filter_for_with(
    has_loudnorm: bool,
    probe: &dyn Fn(&Path) -> Result<Probe, String>,
    measure: &dyn Fn(f64) -> Option<Loudness>,
    path: &Path,
    platform: &str,
) -> Option<String> {
    if !has_loudnorm {
        return None;
    }
    let info = probe(path).ok()?;
    let has_audio = info
        .streams
        .iter()
        .any(|stream| stream.codec_type.as_deref() == Some("audio"));
    if !has_audio {
        return None;
    }
    let target = loudness_target(platform);
    match measure(target) {
        None => Some(format!(
            "loudnorm=I={}:TP=-1.5:LRA=11",
            python_float(target)
        )),
        Some(measured) => Some(build_loudnorm_filter(
            &measured,
            target,
            TRUE_PEAK_TARGET,
            LRA_TARGET,
        )),
    }
}

/// `_cached_encode_is_valid()` with its probe injected.
///
/// A cached rendition is valid only when it probes as a real H.264/AVC video
/// stream and its mtime is not older than the source's.
#[must_use]
pub fn cached_encode_is_valid_with(
    probe: &dyn Fn(&Path) -> Result<Probe, String>,
    cached: &Path,
    source: &Path,
) -> bool {
    let Ok(info) = probe(cached) else {
        return false;
    };
    let Some(stream) = specs::pick_video_stream(&info.streams) else {
        return false;
    };
    let codec = stream
        .codec_name
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(codec.as_str(), "h264" | "avc") {
        return false;
    }
    let (Ok(cached_meta), Ok(source_meta)) = (fs::metadata(cached), fs::metadata(source)) else {
        return false;
    };
    match (cached_meta.modified(), source_meta.modified()) {
        (Ok(cached_time), Ok(source_time)) => cached_time >= source_time,
        _ => false,
    }
}

/// The outcome of executing a [`TransformPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeOutcome {
    /// The file to upload: the source (passthrough) or the rendition.
    pub path: PathBuf,
    /// `passthrough`, `remux` or `transcode`.
    pub action: &'static str,
    /// True when a validated cached rendition was reused.
    pub cached: bool,
    /// The loudness filter applied to a transcode, when one was built.
    pub loudness_filter: Option<String>,
    /// True when ffmpeg was absent and the source was passed through.
    pub degraded: bool,
}

impl EncodeOutcome {
    fn passthrough(path: &Path, degraded: bool) -> Self {
        Self {
            path: path.to_path_buf(),
            action: "passthrough",
            cached: false,
            loudness_filter: None,
            degraded,
        }
    }
}

/// The ffmpeg/ffprobe pair the runner spawns.
#[derive(Debug, Clone)]
pub struct Runner {
    pub ffmpeg: String,
    pub ffprobe: String,
    pub env_hw_encoder: Option<String>,
    pub is_macos: bool,
}

impl Runner {
    /// Resolve the binaries from the environment; `None` when ffmpeg is absent.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let ffmpeg = crate::resolve_ffmpeg()?;
        let ffprobe = crate::resolve_ffprobe().unwrap_or_else(|| "ffprobe".to_owned());
        Some(Self {
            ffmpeg,
            ffprobe,
            env_hw_encoder: std::env::var(HW_ENCODER_ENV_VAR).ok(),
            is_macos: cfg!(target_os = "macos"),
        })
    }

    /// A runner bound to explicit binaries (tests, or a caller that resolved
    /// them itself).
    #[must_use]
    pub fn with_paths(ffmpeg: impl Into<String>, ffprobe: impl Into<String>) -> Self {
        Self {
            ffmpeg: ffmpeg.into(),
            ffprobe: ffprobe.into(),
            env_hw_encoder: None,
            is_macos: false,
        }
    }

    fn run_ffmpeg(&self, args: &[String], timeout: Duration) -> Result<CommandOutput, String> {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push(self.ffmpeg.clone());
        full.extend_from_slice(args);
        run_command(&full, timeout)
    }

    /// `_available_hw_encoders()`: hardware H.264 encoders ffmpeg exposes.
    #[must_use]
    pub fn available_hw_encoders(&self) -> HashSet<String> {
        let args = ["-hide_banner", "-encoders"].map(str::to_owned);
        match self.run_ffmpeg(&args, Duration::from_secs(15)) {
            Ok(output) if output.success => parse_encoders(&output.stdout),
            _ => HashSet::new(),
        }
    }

    /// `resolve_encoder()`: the encoder to use for this profile.
    #[must_use]
    pub fn resolve_encoder(&self, config_hw_encoder: Option<&str>) -> String {
        let available = self.available_hw_encoders();
        resolve_encoder_choice(
            &available,
            self.is_macos,
            self.env_hw_encoder.as_deref(),
            config_hw_encoder,
        )
    }

    /// `_has_filter()`: whether the ffmpeg build exposes `name`.
    #[must_use]
    pub fn has_filter(&self, name: &str) -> bool {
        let args = ["-hide_banner", "-filters"].map(str::to_owned);
        match self.run_ffmpeg(&args, Duration::from_secs(15)) {
            Ok(output) => parse_filters(&output.stdout).contains(name),
            Err(_) => false,
        }
    }

    /// `has_loudnorm()`: whether the ffmpeg build exposes the loudnorm filter.
    #[must_use]
    pub fn has_loudnorm(&self) -> bool {
        let args = ["-hide_banner", "-filters"].map(str::to_owned);
        match self.run_ffmpeg(&args, Duration::from_secs(15)) {
            Ok(output) => output.success && output.stdout.contains(" loudnorm "),
            Err(_) => false,
        }
    }

    /// `get_video_info()`: probe a file with this runner's ffprobe.
    pub fn probe(&self, path: &Path) -> Result<Probe, String> {
        specs::probe_with(&self.ffprobe, path)
    }

    /// `_source_fps()`: the source's frame rate, when it can be probed.
    #[must_use]
    pub fn source_fps(&self, path: &Path) -> Option<f64> {
        let info = self.probe(path).ok()?;
        let video = specs::pick_video_stream(&info.streams)?;
        specs::parse_frame_rate(
            video
                .avg_frame_rate
                .as_deref()
                .or(video.r_frame_rate.as_deref())
                .unwrap_or(""),
        )
    }

    /// `_source_is_hdr()`: true when the source uses an HDR transfer.
    #[must_use]
    pub fn source_is_hdr(&self, path: &Path) -> bool {
        let Ok(info) = self.probe(path) else {
            return false;
        };
        let Some(video) = specs::pick_video_stream(&info.streams) else {
            return false;
        };
        let transfer = video
            .color_transfer
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        HDR_TRANSFERS.contains(&transfer.as_str())
    }

    /// `_has_real_video_stream()`: false only when a probe proves cover art.
    #[must_use]
    pub fn has_real_video_stream(&self, path: &Path) -> bool {
        match self.probe(path) {
            Ok(info) => specs::pick_video_stream(&info.streams).is_some(),
            Err(_) => true,
        }
    }

    /// `measure_loudness()`: the loudnorm analysis pass.
    #[must_use]
    pub fn measure_loudness(&self, path: &Path, target_i: f64) -> Option<Loudness> {
        loudness::measure(Some(&self.ffmpeg), path, target_i)
    }

    /// `_loudness_filter_for()`: the linear-mode filter, the one-pass dynamic
    /// fallback, or `None` when normalisation is unavailable or unnecessary.
    #[must_use]
    pub fn loudness_filter_for(&self, path: &Path, platform: &str) -> Option<String> {
        loudness_filter_for_with(
            self.has_loudnorm(),
            &|candidate| self.probe(candidate),
            &|target| self.measure_loudness(path, target),
            path,
            platform,
        )
    }

    /// `_build_tiktok_cmd()` with the encoder and source fps resolved.
    #[must_use]
    pub fn build_tiktok_cmd(
        &self,
        input: &Path,
        output: &Path,
        profile: &EncodingProfile,
        encoder: Option<&str>,
        sw_preset: &str,
    ) -> Vec<String> {
        let chosen = encoder
            .map(str::to_owned)
            .unwrap_or_else(|| self.resolve_encoder(profile.hw_encoder.as_deref()));
        let source_fps = self.source_fps(input);
        build_tiktok_cmd(
            &self.ffmpeg,
            input,
            output,
            profile,
            &chosen,
            sw_preset,
            source_fps,
        )
    }

    /// `encode_for_platform()`'s platform dispatch.
    pub fn build_cmd(
        &self,
        platform: &str,
        input: &Path,
        output: &Path,
        profile: &EncodingProfile,
    ) -> Result<Vec<String>, EncodeError> {
        match platform {
            "youtube" => Ok(build_youtube_cmd(&self.ffmpeg, input, output, profile)),
            "instagram" | "threads" | "facebook" => {
                Ok(build_instagram_cmd(&self.ffmpeg, input, output, profile))
            }
            "x" => Ok(build_x_cmd(&self.ffmpeg, input, output, profile)),
            "tiktok" => Ok(self.build_tiktok_cmd(input, output, profile, None, "slow")),
            other => Err(EncodeError::UnknownPlatform(other.to_owned())),
        }
    }

    /// `_run_two_pass()`: pass 1 analyses, pass 2 reuses the stats file.
    pub fn run_two_pass(&self, cmd: &[String], tmp_output: &Path) -> Result<CommandOutput, String> {
        let (pass1, pass2, passlog_base) = two_pass_commands(cmd, tmp_output);
        let result = (|| {
            let first = run_command(&pass1, Duration::from_secs(600))?;
            if !first.success {
                return Ok(first);
            }
            run_command(&pass2, Duration::from_secs(900))
        })();
        cleanup_passlog(&passlog_base);
        result
    }

    /// `_run_encode_with_fallback()`: retry with libx264 when a hardware
    /// encoder fails at runtime.
    pub fn run_encode_with_fallback(
        &self,
        cmd: &[String],
        output: &Path,
        profile: &EncodingProfile,
        input: &Path,
        sw_preset: &str,
        audio_filter: Option<&str>,
    ) -> Result<CommandOutput, String> {
        let mut result = run_command(cmd, Duration::from_secs(300))?;
        if !result.success && uses_hw_encoder(cmd) {
            remove_file(output);
            let source_fps = self.source_fps(input);
            for preset in ["slow", "medium"] {
                let mut fallback = build_tiktok_cmd(
                    &self.ffmpeg,
                    input,
                    output,
                    profile,
                    "libx264",
                    preset,
                    source_fps,
                );
                if let Some(filter) = audio_filter {
                    fallback = inject_audio_filter(&fallback, filter);
                }
                result = run_command(&fallback, Duration::from_secs(300))?;
                if result.success {
                    break;
                }
            }
        }
        let _ = sw_preset;
        Ok(result)
    }

    /// `encode_for_platform()`: build, guard, encode atomically, rename.
    pub fn encode_for_platform(
        &self,
        input: &Path,
        output: &Path,
        platform: &str,
        profile: &EncodingProfile,
        loudnorm_filter: Option<&str>,
    ) -> Result<PathBuf, EncodeError> {
        if !self.has_real_video_stream(input) {
            return Err(EncodeError::NoRealVideoStream {
                name: file_name(input),
            });
        }
        let mut cmd = self.build_cmd(platform, input, output, profile)?;
        if self.source_is_hdr(input) {
            if self.has_filter("zscale") {
                cmd = inject_hdr_tonemap(&cmd);
            } else {
                return Err(EncodeError::HdrTonemapUnavailable {
                    name: file_name(input),
                    ffmpeg: self.ffmpeg.clone(),
                });
            }
        }
        if let Some(filter) = loudnorm_filter {
            cmd = inject_audio_filter(&cmd, filter);
        }
        let tmp_output = temp_output_path(output);
        let output_text = output.to_string_lossy().to_string();
        let tmp_text = tmp_output.to_string_lossy().to_string();
        for arg in &mut cmd {
            if *arg == output_text {
                *arg = tmp_text.clone();
            }
        }
        let result = if should_two_pass(&cmd, profile.two_pass) {
            self.run_two_pass(&cmd, &tmp_output)
        } else {
            self.run_encode_with_fallback(
                &cmd,
                &tmp_output,
                profile,
                input,
                "slow",
                loudnorm_filter,
            )
        };
        let result = match result {
            Ok(result) => result,
            Err(message) => {
                remove_file(&tmp_output);
                return Err(EncodeError::Io {
                    path: tmp_output,
                    message,
                });
            }
        };
        if !result.success {
            remove_file(&tmp_output);
            return Err(EncodeError::FfmpegFailed {
                stderr: truncate_chars(&result.stderr, 200),
            });
        }
        if !tmp_output.exists() || file_size(&tmp_output) < MIN_OUTPUT_BYTES {
            remove_file(&tmp_output);
            return Err(EncodeError::EmptyOutput { path: tmp_output });
        }
        replace_encoded_output(&tmp_output, output)?;
        Ok(output.to_path_buf())
    }

    /// `remux_for_platform()`: stream-copy into MP4, zero generation loss.
    pub fn remux_for_platform(&self, input: &Path, output: &Path) -> Result<PathBuf, EncodeError> {
        let tmp_output = temp_output_path(output);
        let cmd = remux_command(&self.ffmpeg, input, &tmp_output);
        let result = match run_command(&cmd, Duration::from_secs(300)) {
            Ok(result) => result,
            Err(message) => {
                remove_file(&tmp_output);
                return Err(EncodeError::RemuxSpawn { message });
            }
        };
        if !result.success {
            remove_file(&tmp_output);
            return Err(EncodeError::RemuxFailed {
                stderr: tail_chars(&result.stderr, 200),
            });
        }
        if !tmp_output.exists() || file_size(&tmp_output) < MIN_OUTPUT_BYTES {
            remove_file(&tmp_output);
            return Err(EncodeError::RemuxEmptyOutput { path: tmp_output });
        }
        fs::rename(&tmp_output, output).map_err(|error| EncodeError::Io {
            path: output.to_path_buf(),
            message: error.to_string(),
        })?;
        Ok(output.to_path_buf())
    }

    /// `_cached_encode_is_valid()`: reject a truncated, wrong-codec or stale
    /// cached rendition.
    #[must_use]
    pub fn cached_encode_is_valid(&self, cached: &Path, source: &Path) -> bool {
        cached_encode_is_valid_with(&|candidate| self.probe(candidate), cached, source)
    }

    /// `_encode_for_platform()`: execute a plan (passthrough, remux or
    /// transcode) with cache validation and cleanup on failure.
    pub fn execute_plan(
        &self,
        input: &Path,
        platform: &str,
        profile: &EncodingProfile,
        plan: &TransformPlan,
    ) -> Result<EncodeOutcome, EncodeError> {
        match plan.action.as_str() {
            "passthrough" => Ok(EncodeOutcome::passthrough(input, false)),
            "remux" => {
                let output = input.with_file_name(format!("{}_mp4.mp4", python_stem(input)));
                if output.exists() && file_size(&output) > MIN_OUTPUT_BYTES {
                    if self.cached_encode_is_valid(&output, input) {
                        return Ok(EncodeOutcome {
                            path: output,
                            action: "remux",
                            cached: true,
                            loudness_filter: None,
                            degraded: false,
                        });
                    }
                    remove_file(&output);
                }
                match self.remux_for_platform(input, &output) {
                    Ok(path) => Ok(EncodeOutcome {
                        path,
                        action: "remux",
                        cached: false,
                        loudness_filter: None,
                        degraded: false,
                    }),
                    Err(error) => {
                        remove_file(&output);
                        Err(error)
                    }
                }
            }
            _ => {
                let output = with_stem(input, &format!("{}_{platform}", python_stem(input)));
                if output.exists() && file_size(&output) > MIN_OUTPUT_BYTES {
                    if self.cached_encode_is_valid(&output, input) {
                        return Ok(EncodeOutcome {
                            path: output,
                            action: "transcode",
                            cached: true,
                            loudness_filter: None,
                            degraded: false,
                        });
                    }
                    remove_file(&output);
                }
                let loudnorm_filter = self.loudness_filter_for(input, platform);
                match self.encode_for_platform(
                    input,
                    &output,
                    platform,
                    profile,
                    loudnorm_filter.as_deref(),
                ) {
                    Ok(path) => Ok(EncodeOutcome {
                        path,
                        action: "transcode",
                        cached: false,
                        loudness_filter: loudnorm_filter,
                        degraded: false,
                    }),
                    Err(error) => {
                        remove_file(&output);
                        Err(error)
                    }
                }
            }
        }
    }
}

/// Execute a plan, degrading to passthrough when ffmpeg is absent.
///
/// This is the "optional when ffmpeg is absent" contract: a machine without
/// ffmpeg uploads the source unchanged rather than blocking the post.
pub fn execute_plan_optional(
    input: &Path,
    platform: &str,
    profile: &EncodingProfile,
    plan: &TransformPlan,
    runner: Option<&Runner>,
) -> Result<EncodeOutcome, EncodeError> {
    match runner {
        Some(runner) => runner.execute_plan(input, platform, profile, plan),
        None => Ok(EncodeOutcome::passthrough(input, true)),
    }
}

// ── Process plumbing ────────────────────────────────────────────────────────

/// The parts of a finished child process the runner reads.
#[derive(Debug, Clone, Default)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run a command with a timeout, reading both pipes concurrently.
///
/// The reader threads are what keep a chatty child (ffmpeg's progress on
/// stderr) from filling the pipe buffer and deadlocking before it exits.
pub fn run_command(args: &[String], timeout: Duration) -> Result<CommandOutput, String> {
    let Some((program, rest)) = args.split_first() else {
        return Err("empty command".to_owned());
    };
    let mut child = Command::new(program)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break Err("timed out".to_owned());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(error.to_string());
            }
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let status = status?;
    Ok(CommandOutput {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr: String::from_utf8_lossy(&stderr).to_string(),
    })
}

/// `_replace_encoded_output()`: rename, retrying transient Windows locks.
fn replace_encoded_output(tmp: &Path, output: &Path) -> Result<(), EncodeError> {
    let backoff = [50_u64, 100, 200];
    for attempt in 0..=backoff.len() {
        match fs::rename(tmp, output) {
            Ok(()) => return Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt < backoff.len() =>
            {
                std::thread::sleep(Duration::from_millis(backoff[attempt]));
            }
            Err(error) => {
                return Err(EncodeError::Io {
                    path: output.to_path_buf(),
                    message: error.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// `_run_two_pass()`'s `finally`: remove every pass-log artifact.
fn cleanup_passlog(passlog_base: &Path) {
    let Some(parent) = passlog_base.parent() else {
        return;
    };
    let Some(prefix) = passlog_base.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(prefix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_strings_parse_like_python() {
        assert_eq!(rate_to_bps("10M"), Some(10_000_000));
        assert_eq!(rate_to_bps("3500k"), Some(3_500_000));
        assert_eq!(rate_to_bps("12000000"), Some(12_000_000));
        assert_eq!(rate_to_bps("nonsense"), None);
    }

    #[test]
    fn the_profile_summary_matches_the_shipped_wording() {
        let profile = EncodingProfile {
            resolution: Some(1920),
            crf: Some(20),
            bitrate: None,
            maxrate: Some("10M".to_owned()),
            fps: Some(60),
            pix_fmt: Some("yuv420p".to_owned()),
            ..EncodingProfile::default()
        };
        assert_eq!(
            profile_summary(&profile),
            "H.264 crf 20, maxrate 10M, long edge 1920, fps cap 60, yuv420p"
        );
    }

    #[test]
    fn python_stem_and_suffix_follow_pathlib() {
        assert_eq!(python_stem(Path::new("clip.mkv")), "clip");
        assert_eq!(python_stem(Path::new("a.b.c")), "a.b");
        assert_eq!(python_stem(Path::new(".hidden")), ".hidden");
        assert_eq!(python_stem(Path::new("a.")), "a.");
        assert_eq!(
            with_stem(Path::new("clip.mkv"), "clip_instagram"),
            PathBuf::from("clip_instagram.mkv")
        );
        assert_eq!(
            with_stem(Path::new("clip"), "clip_x"),
            PathBuf::from("clip_x")
        );
    }
}
