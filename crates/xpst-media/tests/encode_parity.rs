//! Row-by-row parity for the encode runner against the shipped Python engine.
//!
//! The fixture (`tests/fixtures/encode_argv.json`) was captured by driving the
//! real Python functions (`xpst.utils.video.VideoProcessor`,
//! `xpst.media.loudness`, `xpst.media.pipeline.plan_transform`,
//! `xpst.services.upload_service.UploadService`) with a throwaway script that
//! is not committed. Every command line, filter string, decision and error
//! sentence is compared verbatim — nothing here is hand-transcribed.
//!
//! The scripted-stub tests (encode flow, fallback, remux, two-pass, errors)
//! run a shell stub as `ffmpeg`/`ffprobe`; they are `#[cfg(unix)]` because the
//! stub is a POSIX shell script. The pure tests run on every platform.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;
use xpst_media::encode::{
    build_instagram_cmd, build_loudnorm_filter, build_scale_filter, build_tiktok_cmd, build_x_cmd,
    build_youtube_cmd, cached_encode_is_valid_with, double_rate, encoder_video_args,
    inject_audio_filter, inject_hdr_tonemap, loudness_filter_for_with, loudness_target,
    parse_encoders, parse_filters, plan_transform_with, preflight_profile_for_platform,
    profile_for_platform, python_float, remux_command, resolve_encoder_choice, shipped_profile,
    should_two_pass, tiktok_gop, two_pass_commands, EncodeError, EncodingProfile, Runner,
};
use xpst_media::loudness::{Loudness, LRA_TARGET, TRUE_PEAK_TARGET};
use xpst_media::specs::{Probe, Stream};

const FIXTURE: &str = include_str!("fixtures/encode_argv.json");
const FFMPEG: &str = "/usr/bin/ffmpeg";

fn document() -> Value {
    serde_json::from_str(FIXTURE).expect("fixture is valid JSON")
}

fn rows<'a>(doc: &'a Value, key: &str) -> &'a Vec<Value> {
    doc.get(key)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("fixture section `{key}` is an array"))
}

fn text(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or_else(|| panic!("expected a string, got {value}"))
        .to_owned()
}

fn opt_text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn args(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected an argument array, got {value}"))
        .iter()
        .map(text)
        .collect()
}

fn opt_args(value: &Value) -> Option<Vec<String>> {
    if value.is_null() {
        None
    } else {
        Some(args(value))
    }
}

fn profile(value: &Value) -> EncodingProfile {
    EncodingProfile::from_value(&xpst_config::output::from_json(value))
}

fn float(value: &Value) -> f64 {
    match value {
        Value::Number(number) => number.as_f64().expect("number"),
        Value::String(text) => match text.as_str() {
            "nan" => f64::NAN,
            "inf" => f64::INFINITY,
            "-inf" => f64::NEG_INFINITY,
            other => other.parse::<f64>().expect("float string"),
        },
        other => panic!("expected a float, got {other}"),
    }
}

fn opt_float(value: &Value) -> Option<f64> {
    if value.is_null() {
        None
    } else {
        Some(float(value))
    }
}

fn loudness(value: &Value) -> Loudness {
    Loudness {
        input_i: float(&value["input_i"]),
        input_tp: float(&value["input_tp"]),
        input_lra: float(&value["input_lra"]),
        input_thresh: float(&value["input_thresh"]),
    }
}

fn probe_from_json(value: &Value) -> Probe {
    let streams = value
        .get("streams")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| Stream {
                    codec_type: item
                        .get("codec_type")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    codec_name: item
                        .get("codec_name")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    pix_fmt: item
                        .get("pix_fmt")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    width: item.get("width").cloned(),
                    height: item.get("height").cloned(),
                    avg_frame_rate: item
                        .get("avg_frame_rate")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    r_frame_rate: item
                        .get("r_frame_rate")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    bit_rate: item.get("bit_rate").cloned(),
                    attached_pic: item
                        .get("disposition")
                        .and_then(|disposition| disposition.get("attached_pic"))
                        .and_then(Value::as_i64)
                        .is_some_and(|flag| flag != 0),
                    disposition_present: item
                        .get("disposition")
                        .and_then(Value::as_object)
                        .is_some_and(|mapping| !mapping.is_empty()),
                    ..Stream::default()
                })
                .collect()
        })
        .unwrap_or_default();
    Probe {
        streams,
        format: xpst_media::specs::Format {
            duration: value
                .get("format")
                .and_then(|format| format.get("duration"))
                .cloned(),
            bit_rate: value
                .get("format")
                .and_then(|format| format.get("bit_rate"))
                .cloned(),
        },
        ..Probe::default()
    }
}

// ── Pure helpers ────────────────────────────────────────────────────────────

#[test]
fn scale_filter_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "scale_filter");
    assert_eq!(rows.len(), 12, "the fixture lost a scale_filter row");
    for row in rows {
        let long_edge = row["long_edge"].as_i64().expect("long_edge");
        let upscale = row["upscale"].as_bool().expect("upscale");
        let flags = text(&row["flags"]);
        assert_eq!(
            build_scale_filter(long_edge, upscale, &flags),
            text(&row["expected"]),
            "scale_filter {long_edge} upscale={upscale} flags={flags:?}"
        );
    }
}

#[test]
fn double_rate_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "double_rate");
    assert_eq!(rows.len(), 17, "the fixture lost a double_rate row");
    for row in rows {
        let rate = text(&row["rate"]);
        assert_eq!(
            double_rate(&rate),
            text(&row["expected"]),
            "double_rate({rate:?})"
        );
    }
}

#[test]
fn tiktok_gop_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "tiktok_gop");
    assert_eq!(rows.len(), 24, "the fixture lost a tiktok_gop row");
    for row in rows {
        let source_fps = opt_float(&row["source_fps"]);
        let fps_cap = row["fps_cap"].as_i64().expect("fps_cap");
        assert_eq!(
            tiktok_gop(source_fps, fps_cap),
            row["expected"].as_i64().expect("expected"),
            "tiktok_gop({source_fps:?}, {fps_cap})"
        );
    }
}

#[test]
fn loudness_targets_match_python() {
    let doc = document();
    let rows = rows(&doc, "loudness_target");
    assert_eq!(rows.len(), 7, "the fixture lost a loudness_target row");
    for row in rows {
        let platform = text(&row["platform"]);
        assert_eq!(
            loudness_target(&platform),
            float(&row["expected"]),
            "loudness_target({platform})"
        );
    }
    let table = doc["loudness_targets_table"]
        .as_object()
        .expect("loudness_targets_table");
    assert_eq!(table.len(), 6, "the shipped table has six platforms");
    for (platform, expected) in table {
        assert_eq!(
            loudness_target(platform),
            float(expected),
            "table row {platform}"
        );
    }
}

#[test]
fn loudnorm_filter_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "loudnorm_filter");
    assert_eq!(rows.len(), 8, "the fixture lost a loudnorm_filter row");
    for row in rows {
        let measured = loudness(&row["measured"]);
        let target_i = float(&row["target_i"]);
        assert_eq!(
            build_loudnorm_filter(&measured, target_i, TRUE_PEAK_TARGET, LRA_TARGET),
            text(&row["expected"]),
            "loudnorm_filter target={target_i} measured={measured:?}"
        );
    }
}

#[test]
fn python_float_spellings_are_reproduced() {
    assert_eq!(python_float(-14.0), "-14.0");
    assert_eq!(python_float(-1.5), "-1.5");
    assert_eq!(python_float(11.0), "11.0");
    assert_eq!(python_float(f64::NAN), "nan");
    assert_eq!(python_float(f64::INFINITY), "inf");
    assert_eq!(python_float(f64::NEG_INFINITY), "-inf");
}

#[test]
fn filter_and_encoder_parsers_match_python() {
    let doc = document();
    let filter_rows = rows(&doc, "has_filter");
    assert_eq!(filter_rows.len(), 7, "the fixture lost a has_filter row");
    for row in filter_rows {
        let parsed = parse_filters(&text(&row["text"]));
        let name = text(&row["name"]);
        assert_eq!(
            parsed.contains(&name),
            row["expected"].as_bool().expect("expected"),
            "has_filter({name})"
        );
    }
    let encoder_rows = rows(&doc, "available_hw_encoders");
    assert_eq!(encoder_rows.len(), 1, "the fixture lost an encoder row");
    for row in encoder_rows {
        let mut parsed: Vec<String> = parse_encoders(&text(&row["text"])).into_iter().collect();
        parsed.sort();
        let expected: Vec<String> = args(&row["expected"]);
        assert_eq!(parsed, expected, "available_hw_encoders");
    }
}

#[test]
fn resolve_encoder_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "resolve_encoder");
    assert_eq!(rows.len(), 90, "the fixture lost a resolve_encoder row");
    for row in rows {
        let available: HashSet<String> = args(&row["available"]).into_iter().collect();
        let is_macos = row["is_macos"].as_bool().expect("is_macos");
        let env = opt_text(&row["env"]);
        let config_hw = opt_text(&row["config_hw_encoder"]);
        assert_eq!(
            resolve_encoder_choice(&available, is_macos, env.as_deref(), config_hw.as_deref()),
            text(&row["expected"]),
            "resolve_encoder available={available:?} macos={is_macos} env={env:?} config={config_hw:?}"
        );
    }
}

#[test]
fn shipped_and_partial_profiles_match_python() {
    let doc = document();
    let shipped = doc["profiles"]["shipped"].as_object().expect("shipped");
    let partial = doc["profiles"]["partial"].as_object().expect("partial");
    assert_eq!(shipped.len(), 4, "four shipped profiles");
    assert_eq!(partial.len(), 4, "four partial profiles");
    for key in ["youtube", "instagram", "x", "tiktok"] {
        let expected = profile(&shipped[key]);
        let actual = shipped_profile(key).unwrap_or_else(|| panic!("shipped profile {key}"));
        assert_eq!(actual, expected, "shipped profile {key}");
        let document = xpst_config::yaml::from_str(&format!(
            "video:\n  encoding:\n    {key}:\n      resolution: 1080\n"
        ))
        .expect("partial document");
        let partial_profile =
            profile_for_platform(&document, key).expect("partial profile resolves");
        assert_eq!(
            partial_profile,
            profile(&partial[key]),
            "partial profile {key}"
        );
    }
}

// ── Command builders ────────────────────────────────────────────────────────

#[test]
fn builder_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "builders");
    assert_eq!(rows.len(), 27, "the fixture lost a builder row");
    for row in rows {
        let platform = text(&row["platform"]);
        let profile = profile(&row["profile"]);
        let source_fps = opt_float(&row["source_fps"]);
        let encoder = text(&row["encoder"]);
        let input = Path::new("in.mp4");
        let output = Path::new("out.mp4");
        let actual = match platform.as_str() {
            "youtube" => build_youtube_cmd(FFMPEG, input, output, &profile),
            "instagram" => build_instagram_cmd(FFMPEG, input, output, &profile),
            "x" => build_x_cmd(FFMPEG, input, output, &profile),
            "tiktok" => build_tiktok_cmd(
                FFMPEG, input, output, &profile, &encoder, "slow", source_fps,
            ),
            other => panic!("unexpected platform {other}"),
        };
        assert_eq!(
            actual,
            args(&row["expected"]),
            "builder {platform} label={} encoder={encoder} fps={source_fps:?}",
            text(&row["label"])
        );
    }
}

#[test]
fn tiktok_auto_encoder_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "tiktok_auto");
    assert_eq!(rows.len(), 5, "the fixture lost a tiktok_auto row");
    for row in rows {
        let profile = profile(&row["profile"]);
        let source_fps = opt_float(&row["source_fps"]);
        let available: HashSet<String> = args(&row["available"]).into_iter().collect();
        let env = opt_text(&row["env"]);
        let chosen = resolve_encoder_choice(
            &available,
            false,
            env.as_deref(),
            profile.hw_encoder.as_deref(),
        );
        let actual = build_tiktok_cmd(
            FFMPEG,
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &profile,
            &chosen,
            "slow",
            source_fps,
        );
        assert_eq!(
            actual,
            args(&row["expected"]),
            "tiktok_auto available={available:?} env={env:?}"
        );
    }
}

#[test]
fn encoder_video_args_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "encoder_video_args");
    assert_eq!(rows.len(), 24, "the fixture lost an encoder_video_args row");
    for row in rows {
        let encoder = text(&row["encoder"]);
        let profile = profile(&row["profile"]);
        let gop = row["gop"].as_i64().expect("gop");
        let preset = text(&row["sw_preset"]);
        assert_eq!(
            encoder_video_args(&encoder, &profile, gop, &preset),
            args(&row["expected"]),
            "encoder_video_args {encoder} gop={gop} preset={preset}"
        );
    }
}

#[test]
fn filter_injection_rows_match_python() {
    let doc = document();
    let audio_rows = rows(&doc, "inject_audio_filter");
    assert_eq!(
        audio_rows.len(),
        2,
        "the fixture lost an inject_audio_filter row"
    );
    for row in audio_rows {
        let cmd = args(&row["cmd"]);
        let filter = text(&row["filter"]);
        assert_eq!(
            inject_audio_filter(&cmd, &filter),
            args(&row["expected"]),
            "inject_audio_filter {filter}"
        );
    }
    let hdr_rows = rows(&doc, "inject_hdr_tonemap");
    assert_eq!(
        hdr_rows.len(),
        3,
        "the fixture lost an inject_hdr_tonemap row"
    );
    for row in hdr_rows {
        let cmd = args(&row["cmd"]);
        assert_eq!(
            inject_hdr_tonemap(&cmd),
            args(&row["expected"]),
            "inject_hdr_tonemap"
        );
    }
}

#[test]
fn should_two_pass_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "should_two_pass");
    assert_eq!(rows.len(), 6, "the fixture lost a should_two_pass row");
    for row in rows {
        let cmd = args(&row["cmd"]);
        let two_pass = row["two_pass"].as_bool().expect("two_pass");
        assert_eq!(
            should_two_pass(&cmd, two_pass),
            row["expected"].as_bool().expect("expected"),
            "should_two_pass two_pass={two_pass}"
        );
    }
}

#[test]
fn two_pass_commands_match_python() {
    let doc = document();
    let rows = rows(&doc, "two_pass");
    assert_eq!(rows.len(), 1, "the fixture lost the two_pass row");
    for row in rows {
        let cmd = args(&row["cmd"]);
        let tmp_output = PathBuf::from(text(&row["tmp_output"]));
        let (pass1, pass2, passlog_base) = two_pass_commands(&cmd, &tmp_output);
        assert_eq!(pass1, args(&row["pass1"]), "two_pass pass1");
        assert_eq!(pass2, args(&row["pass2"]), "two_pass pass2");
        assert_eq!(
            passlog_base.to_string_lossy(),
            text(&row["passlog_base"]),
            "two_pass passlog_base"
        );
    }
}

#[test]
fn remux_command_matches_python() {
    let doc = document();
    let rows = rows(&doc, "remux");
    assert_eq!(rows.len(), 1, "the fixture lost the remux row");
    for row in rows {
        let source = PathBuf::from(text(&row["source"]));
        let tmp_output = PathBuf::from(text(&row["tmp_output"]));
        assert_eq!(
            remux_command(FFMPEG, &source, &tmp_output),
            args(&row["expected"]),
            "remux_command"
        );
    }
}

// ── Decision tree ───────────────────────────────────────────────────────────

#[test]
fn plan_transform_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "plan_transform");
    assert_eq!(rows.len(), 100, "the fixture lost a plan_transform row");
    // The profile each row was captured with comes from the REAL preflight
    // resolver (`post_preflight._encoding_config`), so the Rust preflight
    // resolver must produce the same profile for every destination — including
    // the empty `EncodingConfig()` for facebook/rumble/bluesky.
    let empty_document = xpst_config::yaml::from_str("version: 4\n").expect("empty document");
    for row in rows {
        let platform = text(&row["platform"]);
        let suffix = text(&row["suffix"]);
        let label = text(&row["label"]);
        let profile = profile(&row["profile"]);
        if label != "passthrough_flag" {
            assert_eq!(
                preflight_profile_for_platform(&empty_document, &platform),
                profile,
                "preflight profile {platform}"
            );
        }
        let input = PathBuf::from(format!("in{suffix}"));
        let compliance =
            |_path: &Path, _platform: &str, _profile: &EncodingProfile| match label.as_str() {
                "compliant" => Ok((true, "h264/yuv420p 1080x1920 within profile".to_owned())),
                "violates" => Ok((false, "codec vp9 != h264".to_owned())),
                "probe_error" => Err("ffprobe exploded".to_owned()),
                other => panic!("unexpected label {other}"),
            };
        let plan = plan_transform_with(&input, &platform, &profile, &compliance);
        assert_eq!(
            plan.action,
            text(&row["action"]),
            "action {platform}{suffix} {label}"
        );
        assert_eq!(
            plan.reasons,
            args(&row["reasons"]),
            "reasons {platform}{suffix} {label}"
        );
        assert_eq!(
            plan.remux_cmd,
            opt_args(&row["remux_cmd"]),
            "remux_cmd {platform}{suffix} {label}"
        );
        assert_eq!(
            plan.transcode_summary,
            opt_text(&row["transcode_summary"]),
            "transcode_summary {platform}{suffix} {label}"
        );
        assert_eq!(
            plan.probe_error,
            opt_text(&row["probe_error"]),
            "probe_error {platform}{suffix} {label}"
        );
    }
}

/// The preflight profile mapping is NOT the upload-service mapping: only
/// `threads` shares Instagram's profile; `facebook`, `rumble`, `bluesky` and
/// an unknown name get an empty `EncodingConfig()` (no maxrate/crf/gop), and
/// the compliance probe still keys on Instagram for them.
#[test]
fn preflight_profile_mapping_matches_python() {
    let document = xpst_config::yaml::from_str("version: 4\n").expect("empty document");
    let instagram = shipped_profile("instagram").expect("instagram profile");
    assert_eq!(
        preflight_profile_for_platform(&document, "threads"),
        instagram,
        "threads shares Instagram's profile"
    );
    for platform in ["facebook", "rumble", "bluesky", "unknown-platform"] {
        let profile = preflight_profile_for_platform(&document, platform);
        assert_eq!(
            profile,
            EncodingProfile::default(),
            "{platform} gets the empty EncodingConfig()"
        );
        assert_eq!(profile.maxrate, None, "{platform} has no maxrate");
        assert_eq!(profile.crf, None, "{platform} has no crf");
        assert_eq!(profile.gop, None, "{platform} has no gop");
    }
    // The upload-service mapping is unchanged: facebook shares Instagram's.
    assert_eq!(
        profile_for_platform(&document, "facebook").expect("facebook upload profile"),
        instagram,
        "the upload service still maps facebook to Instagram"
    );
    assert!(
        profile_for_platform(&document, "rumble").is_err(),
        "the upload service still refuses an unknown platform"
    );
}

/// The remux empty-output sentence is Python's `Remuxed video is empty or too
/// small: <tmp>`, not the encode path's `Encoded video …`.
#[test]
fn remux_empty_output_sentence_matches_python() {
    let doc = document();
    let rows = rows(&doc, "remux_errors");
    assert_eq!(rows.len(), 2, "the fixture lost a remux_errors row");
    for row in rows {
        let label = text(&row["label"]);
        let message = text(&row["message"]);
        let path = PathBuf::from("out.mp4.<TMP>.tmp.mp4");
        let rendered = match label.as_str() {
            "empty_output" | "missing_output" => EncodeError::RemuxEmptyOutput { path }.to_string(),
            other => panic!("unexpected remux error label {other}"),
        };
        assert_eq!(rendered, message, "remux error {label}");
    }
}

/// `_pick_video_stream`'s disposition rule: an untagged still-image codec is
/// cover art only when the `disposition` mapping is ABSENT or EMPTY. A real
/// jpg probe carries a 19-key disposition of zeros, so Python keeps the mjpeg
/// stream and the compliance check reports `codec mjpeg != h264`.
#[test]
fn pick_video_stream_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "pick_video_stream");
    assert_eq!(rows.len(), 7, "the fixture lost a pick_video_stream row");
    for row in rows {
        let label = text(&row["label"]);
        let streams: Vec<Stream> = row["streams"]
            .as_array()
            .expect("streams")
            .iter()
            .map(|item| Stream {
                codec_type: item
                    .get("codec_type")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                codec_name: item
                    .get("codec_name")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                attached_pic: item
                    .get("disposition")
                    .and_then(|disposition| disposition.get("attached_pic"))
                    .and_then(Value::as_i64)
                    .is_some_and(|flag| flag != 0),
                disposition_present: item
                    .get("disposition")
                    .and_then(Value::as_object)
                    .is_some_and(|mapping| !mapping.is_empty()),
                ..Stream::default()
            })
            .collect();
        let picked = xpst_media::specs::pick_video_stream(&streams)
            .and_then(|stream| stream.codec_name.clone());
        assert_eq!(
            picked,
            opt_text(&row["picked"]),
            "pick_video_stream {label}"
        );
    }
}

/// The reviewer's reproduction, pinned: the preflight `_transform` for every
/// publish destination on a compliant 640x480 h264/yuv420p mp4 and on a jpg.
///
/// `facebook`, `rumble` and `bluesky` resolve to an empty `EncodingConfig()`
/// (no maxrate/crf/gop), so the compliant mp4 passes through there while the
/// four real profiles transcode on the 115 Mbps bitrate; the jpg transcode
/// summary is `H.264 long edge 1920, fps cap 60, yuv420p` for those three.
#[test]
fn preflight_transform_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "preflight_transform");
    assert_eq!(rows.len(), 16, "the fixture lost a preflight_transform row");
    let empty_document = xpst_config::yaml::from_str("version: 4\n").expect("empty document");
    for row in rows {
        let label = text(&row["label"]);
        let platform = text(&row["platform"]);
        let suffix = text(&row["suffix"]);
        let probe = probe_from_json(&row["probe"]);
        let resolved = preflight_profile_for_platform(&empty_document, &platform);
        assert_eq!(
            resolved,
            profile(&row["profile"]),
            "preflight profile {label} {platform}"
        );
        let plan = plan_transform_with(
            &PathBuf::from(format!("in{suffix}")),
            &platform,
            &resolved,
            &|_path: &Path, _platform: &str, _profile: &EncodingProfile| {
                Ok(xpst_media::encode::is_platform_compliant(
                    Path::new("in"),
                    &platform,
                    &resolved,
                    &|_| Ok(probe.clone()),
                )
                .expect("compliance check"))
            },
        );
        assert_eq!(
            plan.action,
            text(&row["action"]),
            "action {label} {platform}"
        );
        assert_eq!(
            plan.reasons,
            args(&row["reasons"]),
            "reasons {label} {platform}"
        );
        assert_eq!(
            plan.transcode_summary,
            opt_text(&row["transcode_summary"]),
            "transcode_summary {label} {platform}"
        );
        assert_eq!(
            plan.probe_error,
            opt_text(&row["probe_error"]),
            "probe_error {label} {platform}"
        );
    }
}

// ── Cached-encode validation and loudness selection ─────────────────────────

#[test]
fn cached_encode_validation_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "cached_encode_is_valid");
    assert_eq!(
        rows.len(),
        7,
        "the fixture lost a cached_encode_is_valid row"
    );
    for row in rows {
        let label = text(&row["label"]);
        let dir =
            std::env::temp_dir().join(format!("xpst-media-cache-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let cached = dir.join("cached.mp4");
        let source = dir.join("source.mp4");
        std::fs::write(&cached, b"x".repeat(2048)).expect("cached");
        std::fs::write(&source, b"x".repeat(2048)).expect("source");
        set_mtime(&cached, float(&row["cached_mtime"]));
        set_mtime(&source, float(&row["source_mtime"]));
        let probe_fails = row["probe_fails"].as_bool().expect("probe_fails");
        let info = row["info"].clone();
        let probe = |_path: &Path| -> Result<Probe, String> {
            if probe_fails {
                Err("ffprobe failed".to_owned())
            } else {
                Ok(probe_from_json(&info))
            }
        };
        assert_eq!(
            cached_encode_is_valid_with(&probe, &cached, &source),
            row["expected"].as_bool().expect("expected"),
            "cached_encode_is_valid {label}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn set_mtime(path: &Path, seconds: f64) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open for mtime");
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(seconds);
    file.set_modified(time).expect("set mtime");
}

#[test]
fn loudness_filter_selection_rows_match_python() {
    let doc = document();
    let rows = rows(&doc, "loudness_filter_for");
    assert_eq!(rows.len(), 24, "the fixture lost a loudness_filter_for row");
    for row in rows {
        let platform = text(&row["platform"]);
        let label = text(&row["label"]);
        let has_loudnorm = row["has_loudnorm"].as_bool().expect("has_loudnorm");
        let has_audio = row["has_audio"].as_bool().expect("has_audio");
        let measured = if row["measured"].is_null() {
            None
        } else {
            Some(loudness(&row["measured"]))
        };
        let probe = |_path: &Path| -> Result<Probe, String> {
            let streams = if has_audio {
                vec![Stream {
                    codec_type: Some("audio".to_owned()),
                    codec_name: Some("aac".to_owned()),
                    ..Stream::default()
                }]
            } else {
                vec![Stream {
                    codec_type: Some("video".to_owned()),
                    codec_name: Some("h264".to_owned()),
                    ..Stream::default()
                }]
            };
            Ok(Probe {
                streams,
                ..Probe::default()
            })
        };
        let measure = |_target: f64| measured;
        assert_eq!(
            loudness_filter_for_with(
                has_loudnorm,
                &probe,
                &measure,
                Path::new("in.mp4"),
                &platform
            ),
            opt_text(&row["expected"]),
            "loudness_filter_for {platform} {label}"
        );
    }
}

// ── Scripted-stub tests (POSIX shell) ───────────────────────────────────────

#[cfg(unix)]
mod scripted {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const FILTERS_WITH_ZSCALE: &str = "Filters:\n T.. = Timeline support\n ... aformat          A->A       Convert the input audio to one of the specified formats.\n .. loudnorm          A->A       EBU R128 loudness normalization\n .S zscale            V->V       Apply resizing, colorspace and bit depth conversion.\n ... scale            V->V       Scale the input video size and/or convert the image format.\n ... null             V->V       Pass the video source unchanged to the output.\n ... anull            A->A       Pass the audio source unchanged to the output.\n";
    const FILTERS_WITHOUT_ZSCALE: &str = "Filters:\n T.. = Timeline support\n ... aformat          A->A       Convert the input audio to one of the specified formats.\n .. loudnorm          A->A       EBU R128 loudness normalization\n ... scale            V->V       Scale the input video size and/or convert the image format.\n ... null             V->V       Pass the video source unchanged to the output.\n ... anull            A->A       Pass the audio source unchanged to the output.\n";
    const ENCODERS_WITH_NVENC: &str = "Encoders:\n V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)\n V....D h264_nvenc           NVIDIA NVENC H.264 encoder (codec h264)\n A....D aac                  AAC (Advanced Audio Coding)\n";
    const ENCODERS_SOFTWARE: &str = "Encoders:\n V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)\n A....D aac                  AAC (Advanced Audio Coding)\n";

    fn executable(path: &Path) {
        let mut permissions = std::fs::metadata(path).expect("stub exists").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).expect("chmod");
    }

    fn write_file(path: &Path, body: &str) {
        std::fs::write(path, body).expect("write stub file");
    }

    /// The failure mode a scripted ffmpeg stub applies to encode attempts.
    #[derive(Clone, Copy)]
    enum StubMode {
        AlwaysOk,
        FailHw(&'static str),
        FailNoCrf { fail_slow: bool },
        FailAlways,
    }

    fn ffmpeg_stub(
        dir: &Path,
        log: &Path,
        filters: &str,
        encoders: &str,
        mode: StubMode,
    ) -> PathBuf {
        let filters_file = dir.join("filters.txt");
        let encoders_file = dir.join("encoders.txt");
        write_file(&filters_file, filters);
        write_file(&encoders_file, encoders);
        let fail_block = match mode {
            StubMode::AlwaysOk => String::new(),
            StubMode::FailHw(hw) => format!(
                "prev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-c:v\" ] && [ \"$a\" = \"{hw}\" ]; then printf 'hw encode boom' >&2; exit 1; fi\n  prev=\"$a\"\ndone\n"
            ),
            StubMode::FailNoCrf { fail_slow } => format!(
                "has_crf=0\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$a\" = \"-crf\" ]; then has_crf=1; fi\n  if [ \"$prev\" = \"-preset\" ] && [ \"$a\" = \"slow\" ] && [ \"{fail_slow}\" = \"true\" ]; then printf 'hw encode boom' >&2; exit 1; fi\n  prev=\"$a\"\ndone\nif [ \"$has_crf\" = \"0\" ]; then printf 'hw encode boom' >&2; exit 1; fi\n"
            ),
            StubMode::FailAlways => "printf 'encode boom' >&2\nexit 1\n".to_owned(),
        };
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in\n  -hide_banner)\n    case \"$2\" in\n      -filters) cat '{filters}'; exit 0 ;;\n      -encoders) cat '{encoders}'; exit 0 ;;\n    esac ;;\nesac\nhas_i=0\nfor a in \"$@\"; do\n  if [ \"$a\" = \"-i\" ]; then has_i=1; fi\ndone\nif [ \"$has_i\" = \"0\" ]; then exit 0; fi\nline=\"\"\nfor a in \"$@\"; do line=\"$line$a$(printf '\\037')\"; done\nprintf '%s\\n' \"$line\" >> '{log}'\nlast=\"\"\nfor a in \"$@\"; do last=\"$a\"; done\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-pass\" ] && [ \"$a\" = \"1\" ]; then exit 0; fi\n  prev=\"$a\"\ndone\n{fail_block}if [ \"$last\" != \"-\" ]; then\n  i=0\n  while [ $i -lt 2048 ]; do printf x; i=$((i+1)); done > \"$last\"\nfi\nexit 0\n",
            filters = filters_file.display(),
            encoders = encoders_file.display(),
            log = log.display(),
            fail_block = fail_block,
        );
        let path = dir.join("ffmpeg");
        write_file(&path, &script);
        executable(&path);
        path
    }

    fn ffprobe_stub(dir: &Path, json: &str) -> PathBuf {
        let json_file = dir.join("probe.json");
        write_file(&json_file, json);
        let script = format!("#!/bin/sh\ncat '{}'\n", json_file.display());
        let path = dir.join("ffprobe");
        write_file(&path, &script);
        executable(&path);
        path
    }

    fn video_probe_json(hdr: bool) -> String {
        let transfer = if hdr { "smpte2084" } else { "bt709" };
        format!(
            "{{\"streams\":[{{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"pix_fmt\":\"yuv420p\",\"width\":1080,\"height\":1920,\"avg_frame_rate\":\"30/1\",\"r_frame_rate\":\"30/1\",\"color_transfer\":\"{transfer}\"}},{{\"codec_type\":\"audio\",\"codec_name\":\"aac\"}}],\"format\":{{\"duration\":\"12.5\",\"bit_rate\":\"2000000\"}}}}"
        )
    }

    fn audio_only_probe_json() -> String {
        "{\"streams\":[{\"codec_type\":\"audio\",\"codec_name\":\"aac\"}],\"format\":{}}".to_owned()
    }

    fn read_log(log: &Path) -> Vec<Vec<String>> {
        let Ok(text) = std::fs::read_to_string(log) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                line.split('\u{1f}')
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }

    fn normalize(args: &[String], dir: &Path, stub: &Path) -> Vec<String> {
        let dir_text = dir.to_string_lossy().to_string();
        let stub_text = stub.to_string_lossy().to_string();
        // The stub logs `"$@"`, which excludes `$0`; Python's argv includes the
        // binary, so the comparison prepends it.
        let mut out = vec![FFMPEG.to_owned()];
        for arg in args {
            if *arg == stub_text {
                out.push(FFMPEG.to_owned());
                continue;
            }
            let mut value = arg.clone();
            if let Some(rest) = value.strip_prefix(&dir_text) {
                value = rest.trim_start_matches('/').to_owned();
            }
            if value.starts_with("out.mp4.") && value.contains(".tmp.mp4") {
                value = "out.mp4.<TMP>.tmp.mp4".to_owned();
            } else if value.starts_with("out.mp4.") && value.contains(".tmp_passlog") {
                value = "out.mp4.<TMP>.tmp_passlog".to_owned();
            }
            out.push(value);
        }
        out
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("encode-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn encode_flow_rows_match_python() {
        let doc = document();
        let rows = rows(&doc, "encode_flow");
        assert_eq!(rows.len(), 5, "the fixture lost an encode_flow row");
        for (index, row) in rows.iter().enumerate() {
            let platform = text(&row["platform"]);
            let profile = profile(&row["profile"]);
            let hdr = row["hdr"].as_bool().expect("hdr");
            let zscale = row["zscale"].as_bool().expect("zscale");
            let loudnorm = opt_text(&row["loudnorm"]);
            let hw = opt_text(&row["hw"]);
            let dir = scratch(&format!("flow-{index}"));
            let log = dir.join("argv.log");
            let filters = if zscale {
                FILTERS_WITH_ZSCALE
            } else {
                FILTERS_WITHOUT_ZSCALE
            };
            let encoders = if hw.is_some() {
                ENCODERS_WITH_NVENC
            } else {
                ENCODERS_SOFTWARE
            };
            let mode = match hw.as_deref() {
                Some(name) => StubMode::FailHw(match name {
                    "h264_nvenc" => "h264_nvenc",
                    other => panic!("unexpected hw encoder {other}"),
                }),
                None => StubMode::AlwaysOk,
            };
            let ffmpeg = ffmpeg_stub(&dir, &log, filters, encoders, mode);
            let ffprobe = ffprobe_stub(&dir, &video_probe_json(hdr));
            let runner = Runner::with_paths(
                ffmpeg.to_string_lossy().to_string(),
                ffprobe.to_string_lossy().to_string(),
            );
            let input = dir.join("in.mp4");
            let output = dir.join("out.mp4");
            std::fs::write(&input, b"x".repeat(2048)).expect("input");
            runner
                .encode_for_platform(&input, &output, &platform, &profile, loudnorm.as_deref())
                .unwrap_or_else(|error| panic!("encode_flow {platform}: {error}"));
            let recorded: Vec<Vec<String>> = read_log(&log)
                .iter()
                .map(|args| normalize(args, &dir, &ffmpeg))
                .collect();
            let expected: Vec<Vec<String>> = row["commands"]
                .as_array()
                .expect("commands")
                .iter()
                .map(args)
                .collect();
            assert_eq!(
                recorded, expected,
                "encode_flow {platform} hdr={hdr} zscale={zscale} loudnorm={loudnorm:?} hw={hw:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn fallback_rows_match_python() {
        let doc = document();
        let rows = rows(&doc, "fallback");
        assert_eq!(rows.len(), 4, "the fixture lost a fallback row");
        for (index, row) in rows.iter().enumerate() {
            let platform = text(&row["platform"]);
            let profile = profile(&row["profile"]);
            let source_fps = opt_float(&row["source_fps"]);
            let audio_filter = opt_text(&row["audio_filter"]);
            let fail_slow = row["fail_slow"].as_bool().expect("fail_slow");
            let dir = scratch(&format!("fallback-{index}"));
            let log = dir.join("argv.log");
            let ffmpeg = ffmpeg_stub(
                &dir,
                &log,
                FILTERS_WITH_ZSCALE,
                ENCODERS_WITH_NVENC,
                StubMode::FailNoCrf { fail_slow },
            );
            let ffprobe = ffprobe_stub(&dir, &video_probe_json(false));
            let runner = Runner::with_paths(
                ffmpeg.to_string_lossy().to_string(),
                ffprobe.to_string_lossy().to_string(),
            );
            let input = dir.join("in.mp4");
            let output = dir.join("out.mp4");
            std::fs::write(&input, b"x".repeat(2048)).expect("input");
            let cmd = if platform == "tiktok" {
                build_tiktok_cmd(
                    &ffmpeg.to_string_lossy(),
                    &input,
                    &output,
                    &profile,
                    "h264_nvenc",
                    "slow",
                    source_fps,
                )
            } else {
                build_instagram_cmd(&ffmpeg.to_string_lossy(), &input, &output, &profile)
            };
            runner
                .run_encode_with_fallback(
                    &cmd,
                    &output,
                    &profile,
                    &input,
                    "slow",
                    audio_filter.as_deref(),
                )
                .unwrap_or_else(|error| panic!("fallback {platform}: {error}"));
            let recorded: Vec<Vec<String>> = read_log(&log)
                .iter()
                .map(|args| normalize(args, &dir, &ffmpeg))
                .collect();
            let expected: Vec<Vec<String>> = row["attempts"]
                .as_array()
                .expect("attempts")
                .iter()
                .map(args)
                .collect();
            assert_eq!(
                recorded, expected,
                "fallback {platform} audio={audio_filter:?} fail_slow={fail_slow}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn error_sentences_match_python() {
        let doc = document();
        let rows = rows(&doc, "errors");
        assert_eq!(rows.len(), 3, "the fixture lost an error row");
        for (index, row) in rows.iter().enumerate() {
            let label = text(&row["label"]);
            let platform = text(&row["platform"]);
            let hdr = row["hdr"].as_bool().expect("hdr");
            let zscale = row["zscale"].as_bool().expect("zscale");
            let real_video = row["real_video"].as_bool().expect("real_video");
            let dir = scratch(&format!("error-{index}"));
            let log = dir.join("argv.log");
            let filters = if zscale {
                FILTERS_WITH_ZSCALE
            } else {
                FILTERS_WITHOUT_ZSCALE
            };
            let ffmpeg = ffmpeg_stub(&dir, &log, filters, ENCODERS_SOFTWARE, StubMode::AlwaysOk);
            let probe_json = if real_video {
                video_probe_json(hdr)
            } else {
                audio_only_probe_json()
            };
            let ffprobe = ffprobe_stub(&dir, &probe_json);
            let runner = Runner::with_paths(
                ffmpeg.to_string_lossy().to_string(),
                ffprobe.to_string_lossy().to_string(),
            );
            let input = dir.join("in.mp4");
            let output = dir.join("out.mp4");
            std::fs::write(&input, b"x".repeat(2048)).expect("input");
            let profile = shipped_profile("instagram").expect("instagram profile");
            let error = runner
                .encode_for_platform(&input, &output, &platform, &profile, None)
                .expect_err("the scenario must fail");
            let message = error
                .to_string()
                .replace(&ffmpeg.to_string_lossy().to_string(), FFMPEG);
            assert_eq!(message, text(&row["message"]), "error {label}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn remux_writes_atomically_and_cleans_up_on_failure() {
        let dir = scratch("remux-atomic");
        let log = dir.join("argv.log");
        let ffmpeg = ffmpeg_stub(
            &dir,
            &log,
            FILTERS_WITH_ZSCALE,
            ENCODERS_SOFTWARE,
            StubMode::AlwaysOk,
        );
        let ffprobe = ffprobe_stub(&dir, &video_probe_json(false));
        let runner = Runner::with_paths(
            ffmpeg.to_string_lossy().to_string(),
            ffprobe.to_string_lossy().to_string(),
        );
        let input = dir.join("in.mkv");
        let output = dir.join("out.mp4");
        std::fs::write(&input, b"x".repeat(2048)).expect("input");
        let path = runner
            .remux_for_platform(&input, &output)
            .expect("remux succeeds");
        assert_eq!(path, output);
        assert!(
            output.exists(),
            "the remuxed output lands at the final path"
        );
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files leaked: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_encode_leaves_no_output_and_no_temp() {
        let dir = scratch("encode-fail");
        let log = dir.join("argv.log");
        let ffmpeg = ffmpeg_stub(
            &dir,
            &log,
            FILTERS_WITH_ZSCALE,
            ENCODERS_SOFTWARE,
            StubMode::FailAlways,
        );
        let ffprobe = ffprobe_stub(&dir, &video_probe_json(false));
        let runner = Runner::with_paths(
            ffmpeg.to_string_lossy().to_string(),
            ffprobe.to_string_lossy().to_string(),
        );
        let input = dir.join("in.mp4");
        let output = dir.join("out.mp4");
        std::fs::write(&input, b"x".repeat(2048)).expect("input");
        let profile = shipped_profile("instagram").expect("instagram profile");
        let error = runner
            .encode_for_platform(&input, &output, "instagram", &profile, None)
            .expect_err("the stub fails every attempt");
        assert!(
            error.to_string().starts_with("FFmpeg encoding failed:"),
            "{error}"
        );
        assert!(
            !output.exists(),
            "a failed encode must not land at the final path"
        );
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files leaked: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn execute_plan_degrades_to_passthrough_when_ffmpeg_is_absent() {
        let dir = scratch("optional");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x".repeat(2048)).expect("input");
        let profile = shipped_profile("instagram").expect("instagram profile");
        let plan = xpst_core::preflight::TransformPlan::transcode("instagram", "test");
        let outcome =
            xpst_media::encode::execute_plan_optional(&input, "instagram", &profile, &plan, None)
                .expect("passthrough never fails");
        assert_eq!(outcome.path, input);
        assert_eq!(outcome.action, "passthrough");
        assert!(outcome.degraded, "the outcome records the degradation");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn execute_plan_reuses_a_valid_cache_and_rejects_a_stale_one() {
        let dir = scratch("cache");
        let log = dir.join("argv.log");
        let ffmpeg = ffmpeg_stub(
            &dir,
            &log,
            FILTERS_WITH_ZSCALE,
            ENCODERS_SOFTWARE,
            StubMode::AlwaysOk,
        );
        let ffprobe = ffprobe_stub(&dir, &video_probe_json(false));
        let runner = Runner::with_paths(
            ffmpeg.to_string_lossy().to_string(),
            ffprobe.to_string_lossy().to_string(),
        );
        let input = dir.join("in.mp4");
        let output = dir.join("in_instagram.mp4");
        std::fs::write(&input, b"x".repeat(2048)).expect("input");
        std::fs::write(&output, b"x".repeat(2048)).expect("cached");
        set_mtime(&input, 100.0);
        set_mtime(&output, 200.0);
        let profile = shipped_profile("instagram").expect("instagram profile");
        let plan = xpst_core::preflight::TransformPlan::transcode("instagram", "test");
        let outcome = runner
            .execute_plan(&input, "instagram", &profile, &plan)
            .expect("cached encode is reused");
        assert!(outcome.cached, "a valid cache is reused");
        assert_eq!(outcome.path, output);
        assert!(
            read_log(&log).is_empty(),
            "no ffmpeg call for a valid cache"
        );
        // A stale cache (older than the source) is rejected and re-encoded.
        set_mtime(&output, 50.0);
        let outcome = runner
            .execute_plan(&input, "instagram", &profile, &plan)
            .expect("stale cache is re-encoded");
        assert!(!outcome.cached, "a stale cache is not reused");
        assert!(
            !read_log(&log).is_empty(),
            "the stale cache triggered an encode"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
