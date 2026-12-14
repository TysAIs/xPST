//! `xpst run` — the cycle stamp a byte comparison cannot pin.
//!
//! The `run` document itself used to be held to the shipped Python CLI by the
//! `run_*` rows of `fixtures/local_surface.json` (`tests/local_surface.rs`),
//! both removed with the parity harness (M0.2). This file pins the property
//! those rows structurally could not: the **`health.last_check` write**.
//!
//! The shipped `CrossPostEngine.check_and_post` stamps `last_check` at the END
//! of the branch that processed a candidate — a cycle that fetched a candidate
//! and failed every upload still records that it ran, and `xpst status` renders
//! that stamp as `last_check`. It returns EARLY for an empty cycle (nothing
//! fetched, or everything already posted), so that branch leaves the stamp
//! alone. The Rust `run` did not write it at all, so after the same cycle the
//! two engines disagreed about whether the engine had ever run: Python answered
//! a timestamp, Rust answered `null`.
//!
//! A fixture row cannot see it. The `run_scripted_source_attempted` row
//! compares stdout, and the stamp is a `state.json` fact; the `files` block
//! compares file CONTENT, and a wall-clock stamp is not reproducible. So the
//! property is pinned here, against the real binary and the real state file.
//!
//! Measured before the fix: `last_check: null` after a run that recorded the
//! failure under `posted_videos["111"]`. After it: a naive-UTC stamp in the
//! shipped `_utc_now_iso()` shape.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// A scripted `yt-dlp`: `--dump-json` lists one entry, a download writes the
/// file `-o` names. No network, no real account.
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

/// The ffmpeg stub the engine's own probe reads.
const FFMPEG_STUB: &str = "#!/bin/sh\n\
echo \"ffmpeg version 6.1.1-stub\"\n\
exit 0\n";

/// 2026-12-04T16:00:00Z — 09:00 in America/Denver, INSIDE the 8–23 window.
const INSIDE_WINDOW_MS: i64 = 1_796_400_000_000;

/// The profile's `config.yaml`.
///
/// Built line by line rather than as a `\n\`-continued literal: a
/// backslash-newline in a Rust string literal strips the NEXT line's leading
/// whitespace, which silently flattened `accounts:` and its children to column
/// zero — a config the loader then read as having no accounts at all, so the
/// run answered `no_new_videos` instead of attempting the candidate.
fn config_yaml(dir: &Path, tiktok_source: bool) -> String {
    let mut lines = vec![
        "version: 4".to_string(),
        "video:".to_string(),
        format!("  download_dir: {}/downloads", dir.display()),
        "accounts:".to_string(),
        "  youtube:".to_string(),
        "    enabled: true".to_string(),
        "  x:".to_string(),
        "    enabled: false".to_string(),
        "  instagram:".to_string(),
        "    enabled: false".to_string(),
        "  tiktok:".to_string(),
        "    enabled: false".to_string(),
    ];
    if tiktok_source {
        lines.push("    username: someone".to_string());
    }
    lines.join("\n") + "\n"
}

struct Profile {
    dir: PathBuf,
}

impl Profile {
    /// A scratch profile whose only source is the scripted `yt-dlp` and whose
    /// only destination (YouTube) has no credential — so the candidate is
    /// fetched, downloaded and attempted, and the uploader's own sentence is
    /// the failure the cycle records.
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xpst-run-cycle-stamp-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).expect("scratch profile");
        std::fs::create_dir_all(dir.join("downloads")).expect("downloads");
        std::fs::write(dir.join("config.yaml"), config_yaml(&dir, true)).expect("config");
        for (name, body) in [
            ("yt-dlp", YTDLP_STUB),
            ("ffprobe", FFPROBE_STUB),
            ("ffmpeg", FFMPEG_STUB),
        ] {
            let path = dir.join("bin").join(name);
            std::fs::write(&path, body).expect("stub");
            executable(&path);
        }
        Self { dir }
    }

    fn state(&self) -> Value {
        let text = std::fs::read_to_string(self.dir.join("state.json"))
            .expect("the run must write state.json");
        serde_json::from_str(&text).expect("state.json is JSON")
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

/// The binary, run the way an operator runs it.
fn run_binary(profile: &Profile) -> std::process::Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_xpst"));
    command
        .args(["run", "--json"])
        .env("XPST_CONFIG_DIR", &profile.dir)
        .env("HOME", &profile.dir)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("XPST_NOW_MS", INSIDE_WINDOW_MS.to_string())
        // The live-publish guard is off by default; this test is about the
        // cycle stamp, so it opts in explicitly (the guard's own refusal is
        // pinned by `tests/live_guard.rs`).
        .env("XPST_ALLOW_LIVE_PUBLISH", "1")
        .env("XPST_YTDLP_PATH", profile.dir.join("bin/yt-dlp"))
        .env("XPST_FFPROBE_PATH", profile.dir.join("bin/ffprobe"))
        .env("XPST_FFMPEG_PATH", profile.dir.join("bin/ffmpeg"));
    // The replay must not inherit an operator's own overrides.
    for name in [
        "XPST_X_AUTH_MODE",
        "XPST_AUTH_STATUS_LIVE",
        "XPST_MCP_ALLOW_MUTATIONS",
    ] {
        command.env_remove(name);
    }
    command.output().expect("the binary runs")
}

/// A naive-UTC ISO-8601 stamp in the shipped `_utc_now_iso()` shape:
/// `YYYY-MM-DDTHH:MM:SS.ffffff`, no offset.
fn is_naive_utc_stamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 26 {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    digits(0..4)
        && bytes[4] == b'-'
        && digits(5..7)
        && bytes[7] == b'-'
        && digits(8..10)
        && bytes[10] == b'T'
        && digits(11..13)
        && bytes[13] == b':'
        && digits(14..16)
        && bytes[16] == b':'
        && digits(17..19)
        && bytes[19] == b'.'
        && digits(20..26)
}

#[test]
fn a_run_that_failed_every_upload_still_stamps_last_check() {
    let profile = Profile::new("failed-cycle");
    let output = run_binary(&profile);
    assert_eq!(
        output.status.code(),
        Some(1),
        "a run whose only destination has no credential exits 1: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let state = profile.state();
    // The failure itself is recorded (the tranche-7 review round's B4) …
    let record = &state["posted_videos"]["111"];
    assert!(
        record.is_object(),
        "the failed attempt is recorded under the source id: {state}"
    );
    assert_eq!(
        record["posted_to"].as_object().map(serde_json::Map::len),
        Some(0),
        "a failed attempt records no destination id: {record}"
    );

    // … and so is the CYCLE. This is the property the shipped
    // `check_and_post` ends with and the Rust run did not write.
    let stamp = state["health"]["last_check"]
        .as_str()
        .unwrap_or_else(|| panic!("the cycle must stamp health.last_check: {state}"));
    assert!(
        is_naive_utc_stamp(stamp),
        "the stamp is the shipped naive-UTC shape, got {stamp:?}"
    );
}

#[test]
fn a_run_with_nothing_to_do_does_not_stamp_last_check() {
    // The shipped `check_and_post` returns EARLY for an empty cycle
    // (`engine.py:590` `if not videos: return results`, `:596` `if not
    // new_videos: return results`) — both BEFORE `update_last_check_time()` at
    // `:635`. So a cycle with nothing to do leaves `last_check` untouched, and
    // the round-2 claim that "the stamp is 'the engine ran'" was wrong for this
    // branch. Measured against the shipped engine: `run --json` on an
    // unconfigured source leaves `last_check = None`.
    let profile = Profile::new("empty-cycle");
    std::fs::write(
        profile.dir.join("config.yaml"),
        config_yaml(&profile.dir, false),
    )
    .expect("config");
    let output = run_binary(&profile);
    assert_eq!(
        output.status.code(),
        Some(0),
        "an unconfigured source is `no_new_videos`, exit 0: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let state = profile.state();
    assert_eq!(
        state["health"]["last_check"],
        Value::Null,
        "an empty cycle must NOT stamp health.last_check: {state}"
    );
}
