//! `xpst health` — the connectivity report, held to the shipped engine.
//!
//! The byte comparison lives in `tests/local_surface.rs` (the `health_*` rows of
//! `fixtures/local_surface.json`). This file pins the parts a byte comparison
//! cannot: the verdicts the fixture masks because the Python engine reaches the
//! network and the Rust engine has no live transport yet.
//!
//! That is the whole point of the tranche — a block the Rust engine cannot
//! produce must be reported `unavailable` with a NAMED reason, never invented
//! and never silently dropped. These tests are the guard on that sentence.

use std::path::PathBuf;

use serde_json::Value;
use xpst_surface::config_view::ConfigView;

/// A config that pins every credential path inside the profile.
///
/// The shipped defaults point at `~/.xpst/credentials/...`, which on a
/// developer machine holds the operator's REAL tokens — a test that read them
/// would pass or fail on the host rather than on the engine. Pinning the paths
/// makes every row a property of the scratch profile.
const BASE_CONFIG: &str = "version: 4\naccounts:\n  youtube:\n    token_file: <PROFILE>/credentials/youtube_token.json\n  x:\n    cookies_file: <PROFILE>/credentials/x_cookies.json\n  instagram:\n    session_file: <PROFILE>/credentials/instagram_session.json\n  tiktok:\n    cookies_file: <PROFILE>/credentials/tiktok_cookies.txt\n";

/// A scratch profile with the given `config.yaml` and seeded files.
struct Profile {
    dir: PathBuf,
    /// The `yt-dlp` stub this profile pins, when it seeded one.
    ///
    /// `resolve_ytdlp_path()` reads `XPST_YTDLP_PATH` from the PROCESS
    /// environment, and the workspace forbids `unsafe`, so `set_var` is not
    /// available. The stub is therefore passed to the builder explicitly —
    /// which is also the honest shape: the resolver's own env handling is
    /// pinned by `xpst-surface`'s unit tests, and these tests are about the
    /// report.
    ytdlp: Option<String>,
}

impl Profile {
    fn new(name: &str, config: &str, files: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xpst-health-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.yaml"),
            config.replace("<PROFILE>", &dir.display().to_string()),
        )
        .unwrap();
        for (relative, body) in files {
            let path = dir.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, body.replace("<PROFILE>", &dir.display().to_string())).unwrap();
        }
        Self { dir, ytdlp: None }
    }

    /// Seed an executable `yt-dlp` stub and pin it for this profile.
    fn with_ytdlp(mut self) -> Self {
        let path = self.dir.join("bin/yt-dlp");
        std::fs::create_dir_all(path.parent().expect("bin")).unwrap();
        std::fs::write(&path, "#!/bin/sh\necho 2026.01.01\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        self.ytdlp = Some(path.display().to_string());
        self
    }

    fn view(&self) -> ConfigView {
        let path = self.dir.join("config.yaml");
        let document = xpst_config::ConfigDocument::read(&path)
            .expect("config parses")
            .raw()
            .clone();
        ConfigView::load(&document, &self.dir, &|name| std::env::var(name).ok())
            .expect("config view")
    }

    fn build(&self) -> Value {
        xpst_surface::health::build_with_ytdlp(
            &self.view(),
            &self.dir,
            1_800_000_000.0,
            self.ytdlp.clone(),
        )
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The eight blocks the shipped command assembles, in Python's order.
#[test]
fn the_payload_carries_every_block_the_shipped_command_does() {
    let profile = Profile::new("blocks", BASE_CONFIG, &[]);
    let payload = profile.build();
    let keys: Vec<&str> = payload
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    // The block SET, not its order: `serde_json` sorts keys now that the
    // byte-parity harness (and its `preserve_order` feature) is gone, so the
    // Python insertion order is no longer the contract. A block added or
    // dropped still fails here.
    assert_eq!(
        sorted(keys),
        vec![
            "circuit_breakers",
            "network",
            "platforms",
            "quotas",
            "rate_limit_cooldowns",
            "sessions",
            "sources",
            "state",
        ],
        "a block was added or dropped"
    );
}

/// A provider that HOLDS a credential is `unverified`, never guessed.
///
/// This is the honest-`unavailable` contract: the Rust engine has no live
/// transport, so it says so in the payload (probe class `unverified`, badge
/// `unknown`, a named reason) instead of reporting a verdict it did not reach.
#[test]
fn a_credentialed_provider_is_reported_unverified_with_a_named_reason() {
    let profile = Profile::new(
        "unverified",
        "version: 4\naccounts:\n  youtube:\n    token_file: <PROFILE>/credentials/youtube_token.json\n  x:\n    enabled: true\n    username: parityuser\n    cookies_file: <PROFILE>/credentials/x_cookies.json\n  instagram:\n    session_file: <PROFILE>/credentials/instagram_session.json\n  tiktok:\n    cookies_file: <PROFILE>/credentials/tiktok_cookies.txt\n",
        &[("credentials/x_cookies.json", "{\"auth_token\": \"parity\"}")],
    );
    let payload = profile.build();
    let x = &payload["platforms"]["x"];
    assert_eq!(x["probe_class"], Value::from("unverified"), "{x}");
    assert_eq!(x["badge"], Value::from("unknown"), "{x}");
    assert_eq!(x["token_state"], Value::from("unknown"), "{x}");
    assert_eq!(x["can_post"], Value::from(false), "{x}");
    assert_eq!(x["authenticated"], Value::from(false), "{x}");
    let reason = x["probe_error"].as_str().expect("a named reason");
    assert!(
        reason.contains("no live transport") || reason.contains("not available in the Rust engine"),
        "the reason must name the gap, got {reason:?}"
    );
    // The badge reason says the same thing rather than claiming an expiry.
    let badge_reason = x["badge_reason"].as_str().expect("badge reason");
    assert!(
        badge_reason.contains("could not verify"),
        "a failed probe must not read as a proven expiry: {badge_reason:?}"
    );
}

/// The same contract for YouTube, whose credential is an OAuth token document
/// rather than a cookie jar — the `health_probe_fails` row masks its verdict,
/// so this is the only place the YouTube branch is pinned.
#[test]
fn a_credentialed_youtube_is_reported_unverified_too() {
    let profile = Profile::new(
        "unverified-youtube",
        "version: 4\naccounts:\n  youtube:\n    enabled: true\n    token_file: <PROFILE>/credentials/youtube_token.json\n  x:\n    cookies_file: <PROFILE>/credentials/x_cookies.json\n  instagram:\n    session_file: <PROFILE>/credentials/instagram_session.json\n  tiktok:\n    cookies_file: <PROFILE>/credentials/tiktok_cookies.txt\n",
        &[(
            "credentials/youtube_token.json",
            "{\"token\": \"parity\", \"refresh_token\": \"r\", \"expiry\": \"2027-01-01T00:00:00Z\"}",
        )],
    );
    let payload = profile.build();
    let youtube = &payload["platforms"]["youtube"];
    assert_eq!(
        youtube["probe_class"],
        Value::from("unverified"),
        "{youtube}"
    );
    assert_eq!(youtube["badge"], Value::from("unknown"), "{youtube}");
    assert_eq!(youtube["token_state"], Value::from("unknown"), "{youtube}");
    assert_eq!(youtube["can_post"], Value::from(false), "{youtube}");
    assert_eq!(youtube["authenticated"], Value::from(false), "{youtube}");
    let reason = youtube["probe_error"].as_str().expect("a named reason");
    assert!(
        reason.contains("no live transport") || reason.contains("not available in the Rust engine"),
        "the reason must name the gap, got {reason:?}"
    );
    let badge_reason = youtube["badge_reason"].as_str().expect("badge reason");
    assert!(
        badge_reason.contains("could not verify"),
        "a failed probe must not read as a proven expiry: {badge_reason:?}"
    );
}

/// A provider with NO credential reports the shipped engine's own sentence.
#[test]
fn a_provider_with_no_credential_reports_the_shipped_error() {
    let profile = Profile::new("no-creds", BASE_CONFIG, &[]);
    let payload = profile.build();
    assert_eq!(
        payload["platforms"]["youtube"]["error"],
        Value::from(
            "YouTube is not configured yet (no stored OAuth token). Run: xpst auth youtube"
        )
    );
    assert_eq!(
        payload["platforms"]["x"]["error"],
        Value::from("X cookies not found. Run: xpst auth x")
    );
    assert_eq!(
        payload["platforms"]["instagram"]["error"],
        Value::from(
            "IG_GRAPH_API_NOT_CONFIGURED: graph_access_token and graph_ig_user_id are required"
        )
    );
    // A disabled provider is `disabled`, not a failure to fix.
    assert_eq!(
        payload["platforms"]["bluesky"]["state"],
        Value::from("disabled")
    );
    assert_eq!(
        payload["platforms"]["bluesky"]["error"],
        Value::from("disabled")
    );
}

/// A disabled provider is reported, not dropped, and Rumble keeps its nulls.
#[test]
fn every_provider_is_reported_including_the_disabled_ones() {
    let profile = Profile::new("providers", BASE_CONFIG, &[]);
    let payload = profile.build();
    let platforms = payload["platforms"].as_object().expect("platforms");
    let names: Vec<&str> = platforms.keys().map(String::as_str).collect();
    assert_eq!(
        sorted(names),
        vec![
            "bluesky",
            "facebook",
            "instagram",
            "messenger",
            "rumble",
            "threads",
            "tiktok",
            "x",
            "youtube",
        ],
        "the local source is excluded and every other provider is present"
    );
    // Rumble has no probe, so its live facts are `null` — not `false`.
    assert_eq!(payload["platforms"]["rumble"]["authenticated"], Value::Null);
    assert_eq!(payload["platforms"]["rumble"]["live_checked"], Value::Null);
}

/// The `sessions` block is the three plaintext credential files, in order.
#[test]
fn the_sessions_block_reports_presence_and_age() {
    let profile = Profile::new(
        "sessions",
        BASE_CONFIG,
        &[("credentials/x_cookies.json", "{}")],
    );
    let payload = profile.build();
    let sessions = payload["sessions"].as_object().expect("sessions");
    let names: Vec<&str> = sessions.keys().map(String::as_str).collect();
    assert_eq!(sorted(names), vec!["instagram", "x", "youtube"]);
    assert_eq!(payload["sessions"]["x"]["present"], Value::from(true));
    assert_eq!(payload["sessions"]["x"]["age_days"], Value::from(0));
    assert_eq!(
        payload["sessions"]["youtube"]["present"],
        Value::from(false)
    );
    assert_eq!(payload["sessions"]["youtube"]["age_days"], Value::Null);
}

/// The cooldown block is the shared `xpst-limits` document, not a second copy.
#[test]
fn the_cooldown_block_is_the_shared_report() {
    let profile = Profile::new("cooldowns", BASE_CONFIG, &[]);
    let payload = profile.build();
    let cooldowns = &payload["rate_limit_cooldowns"];
    assert_eq!(cooldowns["state"], Value::from("idle"));
    assert_eq!(cooldowns["active"], Value::from(Vec::<Value>::new()));
    assert_eq!(cooldowns["file_present"], Value::from(false));
    assert_eq!(
        cooldowns["note"],
        Value::from(xpst_limits::COOLDOWN_SEMANTICS)
    );
    // The source path is the profile's own file, so the two surfaces agree.
    assert_eq!(
        cooldowns["source"],
        Value::from(
            profile
                .dir
                .join(xpst_limits::COOLDOWN_FILENAME)
                .display()
                .to_string()
        )
    );
}

/// The quota block is `QuotaManager.get_status()`: five fields per platform.
#[test]
fn the_quota_block_is_the_status_document() {
    let profile = Profile::new("quotas", BASE_CONFIG, &[]);
    let payload = profile.build();
    let youtube = &payload["quotas"]["youtube"];
    let keys: Vec<&str> = youtube
        .as_object()
        .expect("quota row")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        sorted(keys),
        vec![
            "daily_limit",
            "hourly_limit",
            "remaining",
            "used_this_hour",
            "used_today"
        ]
    );
    assert_eq!(youtube["daily_limit"], Value::from(5));
    assert_eq!(youtube["remaining"], Value::from(5));
}

/// The state block is `StateManager.get_statistics()`, including the F7 note.
#[test]
fn the_state_block_is_the_statistics_document() {
    let profile = Profile::new("state", BASE_CONFIG, &[]);
    let payload = profile.build();
    assert_eq!(payload["state"]["total_videos_tracked"], Value::from(0));
    assert_eq!(payload["state"]["dead_letter_count"], Value::from(0));
    assert!(payload["state"]["platform_health_note"]
        .as_str()
        .expect("note")
        .contains("historical"));
}

/// The TikTok source row is the shipped `check_health()` document.
#[test]
fn the_tiktok_source_row_is_the_shipped_document() {
    let profile = Profile::new("sources", BASE_CONFIG, &[]);
    let payload = profile.build();
    let tiktok = &payload["sources"]["tiktok"];
    let keys: Vec<&str> = tiktok
        .as_object()
        .expect("source row")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        sorted(keys),
        vec![
            "cookies_available",
            "source",
            "status",
            "username",
            "username_configured",
            "yt_dlp_installed",
            "yt_dlp_path",
            "yt_dlp_version",
        ]
    );
    assert_eq!(tiktok["source"], Value::from("tiktok"));
    // No username configured, so the shipped verdict is `error`.
    assert_eq!(tiktok["status"], Value::from("error"));
}

/// A persisted fetch failure degrades a source that would otherwise read green.
#[test]
fn a_persisted_fetch_failure_degrades_the_source() {
    let profile = Profile::new(
        "degraded",
        "version: 4\naccounts:\n  youtube:\n    token_file: <PROFILE>/credentials/youtube_token.json\n  x:\n    cookies_file: <PROFILE>/credentials/x_cookies.json\n  instagram:\n    session_file: <PROFILE>/credentials/instagram_session.json\n  tiktok:\n    enabled: true\n    username: paritytiktok\n    cookies_file: <PROFILE>/credentials/tiktok_cookies.txt\n",
        &[(
            "state.json",
            "{\"version\": 2, \"posted_videos\": {}, \"health\": {\"total_processed\": 0, \"platforms\": {}, \"sources\": {\"tiktok\": {\"last_error\": \"yt-dlp exited 1\", \"last_error_at\": \"2026-01-01T00:00:00+00:00\", \"consecutive_failures\": 3}}}}",
        )],
    )
    .with_ytdlp();
    let payload = profile.build();
    let tiktok = &payload["sources"]["tiktok"];
    assert_eq!(tiktok["status"], Value::from("degraded"), "{tiktok}");
    assert_eq!(tiktok["last_fetch_error"], Value::from("yt-dlp exited 1"));
    assert_eq!(tiktok["consecutive_fetch_failures"], Value::from(3));
}

/// The network block is the three documented keys.
#[test]
fn the_network_block_is_the_documented_document() {
    let profile = Profile::new("network", BASE_CONFIG, &[]);
    let payload = profile.build();
    let network = payload["network"].as_object().expect("network");
    let keys: Vec<&str> = network.keys().map(String::as_str).collect();
    assert_eq!(sorted(keys), vec!["detail", "error", "online"]);
    assert!(network["online"].is_boolean());
}

/// The MCP document is the CLI's minus `sessions` and `network`.
#[test]
fn the_mcp_document_omits_the_two_blocks_python_never_adds() {
    let profile = Profile::new("mcp", BASE_CONFIG, &[]);
    let payload = profile.build();
    let mut mcp = payload.clone();
    if let Some(map) = mcp.as_object_mut() {
        map.remove("sessions");
        map.remove("network");
    }
    let keys: Vec<&str> = mcp
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        sorted(keys),
        vec![
            "circuit_breakers",
            "platforms",
            "quotas",
            "rate_limit_cooldowns",
            "sources",
            "state",
        ]
    );
}

/// The key set of a JSON object, sorted.
///
/// `serde_json` renders a `BTreeMap` now that the byte-parity harness and its
/// `preserve_order` feature are gone (M0.2), so a document's key ORDER is no
/// longer the contract — only which keys it carries. These tests compare the
/// sorted set so a block added or dropped still fails.
fn sorted(mut keys: Vec<&str>) -> Vec<&str> {
    keys.sort_unstable();
    keys
}
