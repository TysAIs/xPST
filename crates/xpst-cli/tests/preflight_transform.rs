//! `xpst preflight --transform` — the rendition decision through the real binary.
//!
//! The reviewer's reproduction, pinned end to end: a compliant 640x480
//! h264/yuv420p mp4 and a jpg, run through `xpst preflight <file> --platforms
//! <p> --transform --json` for every publish destination.
//!
//! The preflight profile mapping is NOT the upload-service mapping
//! (`post_preflight._encoding_config`): only `threads` shares Instagram's
//! profile, while `facebook`, `rumble` and `bluesky` resolve to an empty
//! `EncodingConfig()` (no maxrate/crf/gop). So the compliant mp4 passes through
//! for `facebook`/`rumble` while the four real profiles transcode on the
//! 115 Mbps bitrate, and the jpg transcode summary is `H.264 long edge 1920,
//! fps cap 60, yuv420p` for `bluesky`.
//!
//! A destination that cannot publish the file's modality at all is already
//! fully explained by the one modality blocker, so Python returns
//! `transform: null` there: `bluesky` has no video path, and `facebook`/`rumble`
//! have no image path. Those rows assert the null, not a plan.
//!
//! The fixture rows live in `crates/xpst-media/tests/fixtures/encode_argv.json`
//! (`preflight_transform`); this file proves the CLI path serves the same
//! document.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// A scratch profile, removed on drop.
struct Profile {
    dir: PathBuf,
}

impl Profile {
    fn new(name: &str) -> Self {
        let dir =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("preflight-transform-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the profile");
        Self { dir }
    }

    fn write(&self, relative: &str, body: &str) {
        let path = self.dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the parent");
        }
        std::fs::write(&path, body).expect("write the seed");
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.join(relative)
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(unix)]
fn executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path).expect("stub exists").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).expect("chmod");
}

#[cfg(not(unix))]
fn executable(_path: &Path) {}

/// A compliant 640x480 h264/yuv420p mp4 at 115 Mbps, as the reviewer probed.
const COMPLIANT_MP4_PROBE: &str = r#"{"streams":[{"codec_type":"video","codec_name":"h264","pix_fmt":"yuv420p","width":640,"height":480,"avg_frame_rate":"30/1","r_frame_rate":"30/1","bit_rate":"115240576","disposition":{"attached_pic":0}},{"codec_type":"audio","codec_name":"aac","disposition":{"attached_pic":0}}],"format":{"bit_rate":"115240576"}}"#;

/// A jpg: one mjpeg stream with a non-empty disposition block (a real probe
/// carries 19 keys of zeros), so Python keeps the stream and reports
/// `codec mjpeg != h264` rather than "no real video stream".
const JPG_PROBE: &str = r#"{"streams":[{"codec_type":"video","codec_name":"mjpeg","pix_fmt":"yuvj420p","width":64,"height":64,"avg_frame_rate":"25/1","r_frame_rate":"25/1","disposition":{"attached_pic":0,"default":0}}],"format":{}}"#;

/// Seed the ffmpeg/ffprobe stubs and the media file, then run the binary.
fn preflight(profile: &Profile, platform: &str, file: &str, probe: &str) -> Value {
    let ffmpeg = profile.path("bin/ffmpeg");
    profile.write("bin/ffmpeg", "#!/bin/sh\nexit 0\n");
    executable(&ffmpeg);
    let ffprobe = profile.path("bin/ffprobe");
    profile.write(
        "bin/ffprobe",
        &format!("#!/bin/sh\ncat <<'JSON'\n{probe}\nJSON\n"),
    );
    executable(&ffprobe);
    profile.write(file, &"x".repeat(2048));

    let mut command = Command::new(env!("CARGO_BIN_EXE_xpst"));
    command
        .args([
            "preflight",
            &profile.path(file).to_string_lossy(),
            "--platforms",
            platform,
            "--transform",
            "--json",
        ])
        .env("XPST_CONFIG_DIR", &profile.dir)
        .env("HOME", &profile.dir)
        .env("XPST_FFMPEG_PATH", &ffmpeg)
        .env("XPST_FFPROBE_PATH", &ffprobe)
        .env("COLUMNS", "80")
        .env("NO_COLOR", "1")
        .env("TERM", "dumb");
    for (name, _) in std::env::vars() {
        if name.starts_with("XPST_") {
            command.env_remove(&name);
        }
    }
    command
        .env("XPST_CONFIG_DIR", &profile.dir)
        .env("HOME", &profile.dir)
        .env("XPST_FFMPEG_PATH", &ffmpeg)
        .env("XPST_FFPROBE_PATH", &ffprobe);
    let output = command.output().expect("run the binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!(
            "preflight {platform} did not print JSON ({error}): {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// The destination's `transform` value (may be `null` when the modality is
/// blocked).
fn transform_for(profile: &Profile, platform: &str, file: &str, probe: &str) -> Value {
    let payload = preflight(profile, platform, file, probe);
    payload["destinations"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["platform"] == platform))
        .and_then(|item| item.get("transform"))
        .cloned()
        .unwrap_or_else(|| panic!("no transform key for {platform}: {payload}"))
}

#[test]
fn a_compliant_mp4_passes_through_for_facebook_and_rumble() {
    for platform in ["facebook", "rumble"] {
        let profile = Profile::new(&format!("mp4-{platform}"));
        profile.write("config.yaml", "version: 4\n");
        let transform = transform_for(&profile, platform, "in.mp4", COMPLIANT_MP4_PROBE);
        assert_eq!(
            transform["action"], "passthrough",
            "{platform} must pass a compliant mp4 through: {transform}"
        );
        assert_eq!(
            transform["reasons"],
            serde_json::json!([
                "streams satisfy profile (h264/yuv420p 640x480 within instagram profile)",
                "container .mp4 natively accepted"
            ]),
            "{platform} reasons"
        );
        assert_eq!(transform["transcode_summary"], Value::Null, "{platform}");
    }
}

#[test]
fn a_compliant_mp4_has_no_transform_for_bluesky_because_it_has_no_video_path() {
    let profile = Profile::new("mp4-bluesky");
    profile.write("config.yaml", "version: 4\n");
    let transform = transform_for(&profile, "bluesky", "in.mp4", COMPLIANT_MP4_PROBE);
    assert_eq!(
        transform,
        Value::Null,
        "bluesky cannot publish video, so the modality blocker replaces the plan"
    );
}

#[test]
fn a_compliant_mp4_transcodes_for_the_four_real_profiles() {
    for (platform, reason, summary) in [
        (
            "youtube",
            "streams violate profile: bitrate 115240576 exceeds 10M (+25% tolerance)",
            "H.264 bitrate 8M, maxrate 10M, long edge 1920, fps cap 60, yuv420p",
        ),
        (
            "instagram",
            "streams violate profile: bitrate 115240576 exceeds 10M (+25% tolerance)",
            "H.264 crf 20, maxrate 10M, long edge 1920, fps cap 60, yuv420p",
        ),
        (
            "x",
            "streams violate profile: bitrate 115240576 exceeds 12M (+25% tolerance)",
            "H.264 bitrate 10M, maxrate 12M, long edge 1920, fps cap 60, yuv420p",
        ),
        (
            "tiktok",
            "streams violate profile: bitrate 115240576 exceeds 10M (+25% tolerance)",
            "H.264 crf 20, maxrate 10M, long edge 1920, fps cap 60, yuv420p",
        ),
        (
            "threads",
            "streams violate profile: bitrate 115240576 exceeds 10M (+25% tolerance)",
            "H.264 crf 20, maxrate 10M, long edge 1920, fps cap 60, yuv420p",
        ),
    ] {
        let profile = Profile::new(&format!("mp4-{platform}"));
        profile.write("config.yaml", "version: 4\n");
        let transform = transform_for(&profile, platform, "in.mp4", COMPLIANT_MP4_PROBE);
        assert_eq!(
            transform["action"], "transcode",
            "{platform} must transcode the 115 Mbps file: {transform}"
        );
        assert_eq!(
            transform["reasons"],
            serde_json::json!([reason]),
            "{platform} reasons"
        );
        assert_eq!(
            transform["transcode_summary"], summary,
            "{platform} summary"
        );
    }
}

#[test]
fn a_jpg_transcodes_with_the_empty_profile_summary_for_bluesky() {
    let profile = Profile::new("jpg-bluesky");
    profile.write("config.yaml", "version: 4\n");
    let transform = transform_for(&profile, "bluesky", "in.jpg", JPG_PROBE);
    assert_eq!(
        transform["action"], "transcode",
        "bluesky must transcode a jpg: {transform}"
    );
    assert_eq!(
        transform["reasons"],
        serde_json::json!(["streams violate profile: codec mjpeg != h264"]),
        "bluesky reasons"
    );
    assert_eq!(
        transform["transcode_summary"], "H.264 long edge 1920, fps cap 60, yuv420p",
        "bluesky summary"
    );
}

#[test]
fn a_jpg_has_no_transform_for_facebook_and_rumble_because_they_have_no_image_path() {
    for platform in ["facebook", "rumble"] {
        let profile = Profile::new(&format!("jpg-{platform}"));
        profile.write("config.yaml", "version: 4\n");
        let transform = transform_for(&profile, platform, "in.jpg", JPG_PROBE);
        assert_eq!(
            transform,
            Value::Null,
            "{platform} cannot publish images, so the modality blocker replaces the plan"
        );
    }
}
