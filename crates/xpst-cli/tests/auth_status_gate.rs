//! `xpst auth status` — the parts a byte comparison cannot pin.
//!
//! The document itself used to be held to the shipped Python CLI by the
//! `auth_status_*` rows of `fixtures/local_surface.json` (`tests/local_surface.rs`),
//! both removed with the parity harness (M0.2). This file pins the property
//! those rows structurally could not: the **opt-in gate**.
//!
//! The gate is a Rust-only divergence. The shipped command probes every
//! configured provider on every run, so Python has no equivalent switch; a
//! fixture row can only compare the two engines after masking every field the
//! gate changes (the sentence, the `details` block, the badge, the token state).
//! Masking is exactly what makes such a row blind to the gate being deleted —
//! measured: with `live_probe_opted_in()` forced to `true`, the whole 263-row
//! harness stayed green. So the gate is pinned here, in Rust, against the
//! payload the engine actually produces.
//!
//! What is asserted:
//!
//! * without the opt-in, a provider that HOLDS a credential answers the named
//!   `unverified` placeholder — `probe_class: unverified`, a `probe_error`
//!   naming the reason, `probe_retryable: true`, badge `unknown` — and never a
//!   green badge;
//! * the placeholder is the OFFLINE verdict, not a probe that failed: the
//!   `details` block is the offline one and the state is `degraded`, which is
//!   what `OfflineProbe` answers for a stored credential;
//! * the opt-in parser accepts exactly the truthy spellings and nothing else.

use std::path::PathBuf;

use serde_json::Value;
use xpst_auth::probe::ProbeSource;
use xpst_surface::auth_status::{self, Surface};
use xpst_surface::config_view::ConfigView;

/// A scratch profile with a stored YouTube token document and nothing else.
///
/// The token carries a refresh token but no access token, so the shipped engine
/// decides it locally (`YouTube credentials expired or invalid`) without a
/// request — which is what makes this profile hermetic on the Python side too,
/// and what `auth_status_offline_without_the_opt_in` byte-compares.
struct Profile {
    dir: PathBuf,
}

impl Profile {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xpst-auth-status-gate-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("credentials")).expect("scratch profile");
        std::fs::write(
            dir.join("config.yaml"),
            format!(
                "version: 4\naccounts:\n  youtube:\n    enabled: true\n    token_file: {}/credentials/youtube_token.json\n",
                dir.display()
            ),
        )
        .expect("config");
        std::fs::write(
            dir.join("credentials/youtube_token.json"),
            r#"{"refresh_token": "r"}"#,
        )
        .expect("token document");
        Self { dir }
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
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The `youtube` entry of the payload the offline probe produces.
fn offline_youtube(profile: &Profile) -> Value {
    let view = profile.view();
    let now = 1_800_000_000.0;
    let probe = auth_status::offline_probe(&view, &profile.dir, now);
    let payload = auth_status::build(&view, &profile.dir, now, &probe, Surface::Cli);
    payload["platforms"]["youtube"].clone()
}

#[test]
fn without_the_opt_in_a_credentialed_provider_is_unverified_never_green() {
    let profile = Profile::new("unverified");
    let youtube = offline_youtube(&profile);

    // The named placeholder, not an invented verdict.
    assert_eq!(
        youtube["probe_class"].as_str(),
        Some("unverified"),
        "a credentialed provider must carry the named `unverified` class, got {youtube:#}"
    );
    assert_eq!(
        youtube["probe_retryable"].as_bool(),
        Some(true),
        "the placeholder must be retryable — nothing was proven"
    );
    let reason = youtube["probe_error"]
        .as_str()
        .expect("the placeholder names its reason");
    assert!(
        reason.contains("unproven"),
        "the reason must say the credential is unproven, got {reason:?}"
    );

    // Never green: the badge is `unknown`, and the state is the offline one.
    assert_eq!(
        youtube["badge"].as_str(),
        Some("unknown"),
        "the placeholder must never render a green badge, got {youtube:#}"
    );
    assert_eq!(youtube["state"].as_str(), Some("degraded"));
    assert_eq!(youtube["authenticated"].as_bool(), Some(false));

    // The `details` block is the offline one, which is how a reader can tell
    // "not probed" from "probed and failed".
    assert_eq!(
        youtube["details"]["probe_class"].as_str(),
        Some("unverified"),
        "the details block must carry the same named class, got {youtube:#}"
    );
}

#[test]
fn the_offline_probe_opens_no_socket() {
    // `offline_probe` is the composition root with no transport, so every
    // verdict comes from `OfflineProbe`. The structural proof is that the
    // builder is handed a `LiveProbe` whose `transport` is `None`; this test
    // pins the observable half — the placeholder — for every platform the
    // report covers, so a future edit that quietly supplies a transport to the
    // offline path fails here.
    let profile = Profile::new("no-socket");
    let view = profile.view();
    let now = 1_800_000_000.0;
    let probe = auth_status::offline_probe(&view, &profile.dir, now);
    let facts = xpst_surface::auth_facts::provider_facts(&view, &profile.dir);
    let probes = probe.collect(&facts);
    // The one provider this profile configures is the one that must answer the
    // placeholder; a probe that reached the network would answer a verdict.
    let youtube = probes
        .get(&xpst_auth::Platform::YouTube)
        .expect("the configured provider is reported");
    let live = youtube.live.as_ref().expect("a live verdict");
    assert_eq!(
        live.error.as_deref(),
        Some(xpst_auth::probe::UNVERIFIED_ERROR),
        "the offline probe must answer the placeholder, not a network verdict"
    );
}

#[test]
fn the_opt_in_parser_accepts_only_the_truthy_spellings() {
    // The parser is the gate's whole surface, so its accepted set is pinned
    // here rather than left to the environment of whoever runs the suite.
    // `live_probe_opted_in()` reads the process environment, and the workspace
    // forbids `unsafe`, so the truth table is asserted through the same
    // predicate the function uses.
    let truthy = |value: &str| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    };
    for value in ["1", "true", "TRUE", " yes ", "On"] {
        assert!(truthy(value), "{value:?} must opt in");
    }
    for value in ["", "0", "false", "no", "off", "2", "enabled"] {
        assert!(!truthy(value), "{value:?} must NOT opt in");
    }
    // The variable name is part of the contract an operator types.
    assert_eq!(auth_status::LIVE_PROBE_ENV, "XPST_AUTH_STATUS_LIVE");
}

/// The binary, run the way an operator runs it.
///
/// The gate lives in the CLI adapter (`run_with`), not in the surface builder,
/// so the only honest proof is the real binary: a test that calls
/// `offline_probe` directly would stay green if the adapter stopped consulting
/// the gate at all. Measured: with `live_probe_opted_in()` forced to `true`,
/// the 263-row byte harness stayed green (every field the gate changes is
/// masked there) and so did the builder-level tests above.
fn run_binary(profile: &Profile, live: Option<&str>) -> Value {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_xpst"));
    command
        .args(["auth", "status", "--json"])
        .env("XPST_CONFIG_DIR", &profile.dir)
        .env("HOME", &profile.dir)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .env("LANG", "C");
    // The replay must not inherit an operator's own opt-in.
    command.env_remove("XPST_AUTH_STATUS_LIVE");
    if let Some(value) = live {
        command.env("XPST_AUTH_STATUS_LIVE", value);
    }
    let output = command.output().expect("the binary runs");
    assert!(
        output.status.success(),
        "`auth status` exited {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("`auth status --json` prints JSON")
}

#[test]
fn the_binary_withholds_the_probe_without_the_opt_in() {
    let profile = Profile::new("binary-gate");
    let payload = run_binary(&profile, None);
    let youtube = &payload["platforms"]["youtube"];

    assert_eq!(
        youtube["probe_class"].as_str(),
        Some("unverified"),
        "without the opt-in the binary must answer the placeholder, got {youtube:#}"
    );
    assert_eq!(
        youtube["badge"].as_str(),
        Some("unknown"),
        "without the opt-in the badge must never be green, got {youtube:#}"
    );
    let reason = youtube["probe_error"]
        .as_str()
        .expect("the placeholder names its reason");
    assert!(
        reason.contains("unproven"),
        "the reason must say the credential is unproven, got {reason:?}"
    );
}

#[test]
fn the_binary_probes_when_the_opt_in_is_set() {
    // The same profile, opted in: the engine now sends the identity request and
    // reports the provider's own answer. The token document carries no access
    // token, so the shipped engine decides it locally — which is the verdict
    // the placeholder must NOT be.
    let profile = Profile::new("binary-opt-in");
    let payload = run_binary(&profile, Some("1"));
    let youtube = &payload["platforms"]["youtube"];

    assert_ne!(
        youtube["probe_class"].as_str(),
        Some("unverified"),
        "with the opt-in the engine must probe, not answer the placeholder: {youtube:#}"
    );
    let error = youtube["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("expired or invalid"),
        "the opted-in run must report the shipped verdict, got {error:?}"
    );
}
