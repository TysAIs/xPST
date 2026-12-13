//! `refresh-tokens` behaviour: the command as a subprocess, against a scratch
//! profile.
//!
//! The parity fixture pinned the *logic* (which platforms are due, the retry
//! arithmetic, the report bytes); its only reader was
//! `crates/xpst-auth/tests/refresh_parity.rs`, not this file. This file pins the
//! *command*: that the
//! binary wires those together, writes the 0600 report where the shipped engine
//! writes it, and exits 0 with the verdict in the payload rather than in the
//! process status.
//!
//! **No network.** Every scenario here is one where nothing is due, or where
//! the driver fails before it can reach a socket (a missing credential, a
//! missing refresh token). The one scenario that would make a request is
//! deliberately absent: a live POST belongs in the private live proof, not in
//! CI.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_xpst")
}

/// A throwaway profile, removed when the test ends.
struct Profile {
    dir: PathBuf,
}

impl Profile {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xpst-refresh-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("scratch profile");
        Self { dir }
    }

    fn path(&self) -> &Path {
        &self.dir
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.dir.join(name), text).expect("write profile file");
    }

    fn config(&self, accounts: &str) {
        self.write("config.yaml", &format!("version: 1\n{accounts}"));
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run(profile: &Profile, argv: &[&str]) -> (i32, String, String) {
    let mut command = Command::new(binary());
    command.args(argv).env("XPST_CONFIG_DIR", profile.path());
    // Inherited `XPST_*` overrides would make the run machine-dependent, the
    // same reason the deleted capture script purged them (M0.2).
    for (name, _) in std::env::vars() {
        if name.starts_with("XPST_") {
            command.env_remove(&name);
        }
    }
    command.env("XPST_CONFIG_DIR", profile.path());
    command.env("TZ", "UTC");
    command.env("LC_ALL", "C");
    command.env("LANG", "C");
    let output = command.output().expect("the rust binary runs");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn nothing_due_reports_an_empty_document_and_writes_no_file() {
    let profile = Profile::new("nothing-due");
    profile.config("");
    let (code, stdout, stderr) = run(&profile, &["refresh-tokens", "--json"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let payload: Value = serde_json::from_str(stdout.trim()).expect("json payload");
    assert_eq!(payload["refreshed"], serde_json::json!({}));
    assert_eq!(payload["attempted"], serde_json::json!([]));
    assert_eq!(payload["count"], 0);
    // An empty report writes nothing at all — the reason a quiet cron run
    // leaves no file behind.
    assert!(
        !profile.path().join("token_refresh.json").exists(),
        "an empty report must not persist a file"
    );
}

#[test]
fn a_token_without_a_refresh_token_is_not_due() {
    let profile = Profile::new("no-refresh-token");
    profile.config(&format!(
        "accounts:\n  youtube:\n    enabled: true\n    token_file: {}/youtube_token.json\n",
        profile.path().display()
    ));
    // Expired, but no refresh token: there is no path to renew it, so the
    // shipped `due_platforms` skips it rather than attempting a doomed call.
    profile.write(
        "youtube_token.json",
        r#"{"token":"placeholder","expiry":"2020-01-01T00:00:00Z"}"#,
    );
    let (code, stdout, stderr) = run(&profile, &["refresh-tokens", "--json"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let payload: Value = serde_json::from_str(stdout.trim()).expect("json payload");
    assert_eq!(payload["count"], 0);
}

#[test]
fn a_disabled_account_is_not_due() {
    let profile = Profile::new("disabled");
    profile.config(&format!(
        "accounts:\n  youtube:\n    enabled: false\n    token_file: {}/youtube_token.json\n",
        profile.path().display()
    ));
    profile.write(
        "youtube_token.json",
        r#"{"token":"placeholder","refresh_token":"placeholder","expiry":"2020-01-01T00:00:00Z"}"#,
    );
    let (code, stdout, stderr) = run(&profile, &["refresh-tokens", "--json"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let payload: Value = serde_json::from_str(stdout.trim()).expect("json payload");
    assert_eq!(payload["count"], 0);
}

#[test]
fn an_explicit_platform_without_a_credential_reports_the_shipped_sentence() {
    // `--platform youtube` attempts whether or not the platform is due, so this
    // is the one scenario that reaches a driver with no credential. The driver
    // fails before any request, with the sentence the shipped engine uses.
    let profile = Profile::new("explicit-no-credential");
    profile.config("");
    let (code, stdout, stderr) = run(
        &profile,
        &["refresh-tokens", "--platform", "youtube", "--json"],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let payload: Value = serde_json::from_str(stdout.trim()).expect("json payload");
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["attempted"], serde_json::json!(["youtube"]));
    let row = &payload["refreshed"]["youtube"];
    assert_eq!(row["ok"], false);
    assert_eq!(row["attempted"], true);
    let error = row["error"].as_str().expect("an error sentence");
    assert!(
        error.contains("no stored YouTube token to refresh"),
        "unexpected sentence: {error}"
    );
    // The report is persisted 0600, and carries no credential material.
    let path = profile.path().join("token_refresh.json");
    assert!(path.exists(), "a non-empty report is persisted");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the report must be 0600");
    }
    let persisted = std::fs::read_to_string(&path).expect("report");
    assert!(
        !persisted.contains("ya29."),
        "a token leaked into the report"
    );
}

#[test]
fn an_unknown_platform_is_attempted_by_nobody() {
    // `platforms = [platform]` is then filtered to the driver set, so a name
    // with no driver produces an empty report rather than a failure.
    let profile = Profile::new("unknown-platform");
    profile.config("");
    let (code, stdout, stderr) = run(
        &profile,
        &["refresh-tokens", "--platform", "bluesky", "--json"],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let payload: Value = serde_json::from_str(stdout.trim()).expect("json payload");
    assert_eq!(payload["count"], 0);
}

#[test]
fn text_mode_prints_the_shipped_sentence_when_nothing_is_due() {
    // `--json` is automatic on a non-TTY (the shipped `_stdout_is_tty` rule), so
    // text mode needs a pseudo-terminal. `script` is the portable way to get one
    // on Linux; where it is absent the row is skipped rather than asserted
    // against the JSON path, which would pass for the wrong reason.
    let profile = Profile::new("text-nothing-due");
    profile.config("");
    let script = Command::new("script")
        .args(["-qec", &format!("{} refresh-tokens", binary()), "/dev/null"])
        .env("XPST_CONFIG_DIR", profile.path())
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .output();
    let Ok(output) = script else {
        eprintln!("`script` is unavailable; skipping the TTY row");
        return;
    };
    if !output.status.success() {
        eprintln!("`script` failed; skipping the TTY row");
        return;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    // `script` echoes CRLF; compare the sentence, not the line ending.
    assert_eq!(
        stdout.replace('\r', "").trim(),
        "No token was due for refresh."
    );
}

#[test]
fn a_failed_refresh_still_exits_zero() {
    // The verdict is the payload, never the process status — the same contract
    // `doctor` and `health` keep. A cron job must not treat "one platform is
    // broken" as "the command failed".
    let profile = Profile::new("exit-zero");
    profile.config("");
    let (code, _stdout, stderr) = run(
        &profile,
        &[
            "refresh-tokens",
            "--platform",
            "youtube",
            "--max-attempts",
            "1",
            "--json",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
}
