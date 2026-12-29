//! The live-publish guard, driven through the real binary.
//!
//! `crates/xpst-publish/src/guard.rs` pins the decision table. This file pins
//! the thing the decision is for: a batch command run against a profile that
//! WOULD publish must refuse, write nothing, and say how to allow it — and the
//! same command with `XPST_ALLOW_LIVE_PUBLISH=1` must get past the guard.
//!
//! Why a binary test and not a local-surface row (the rows were removed with the
//! parity harness in M0.2): the refusal is a *divergence*
//! (the shipped engine has no such switch), so a byte row can only record the
//! exit code. The sentence, the "nothing was written" half and the switch's
//! effect are properties of the real process, so they are asserted here.
//!
//! The profile is a scratch directory with one connected destination and no
//! credential: a run that got past the guard would fetch, download and attempt
//! an upload, so "nothing was written" is a real assertion rather than a
//! tautology.

use std::path::{Path, PathBuf};
use std::process::Command;

/// A scratch profile, removed on drop.
struct Profile {
    dir: PathBuf,
}

impl Profile {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("live-guard-{name}"));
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

/// One connected destination (YouTube, no credential) and no source configured:
/// a run reaches the source fetch and answers `no_new_videos` — the cycle the
/// guard is in front of.
const ONE_DESTINATION_CONFIG: &str = "version: 4\naccounts:\n  youtube:\n    enabled: true\n  x:\n    enabled: false\n  instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n";

/// A due schedule entry whose media file exists: a `schedule run` that got past
/// the guard would claim it and attempt the upload.
const DUE_ENTRY: &str = r#"[{"id": "e-live", "scheduled_time": "2020-01-01T00:00:00+00:00", "status": "pending", "video_path": "<PROFILE>/downloads/clip1.mp4", "caption": "live", "platforms": ["youtube"]}]"#;

/// A state document with one record missing YouTube and one recorded failure,
/// both with their file present: `backfill` and `failures retry` would attempt
/// them.
const STATE: &str = r#"{"version": 2, "posted_videos": {"tiktok:111": {"caption": "one", "posted_to": {"youtube": {"id": "yt-post-1", "url": "https://youtube.com/shorts/yt-post-1"}}, "errors": {"youtube": {"error": "boom"}}}}, "health": {"total_processed": 1, "platforms": {}}}"#;

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_xpst")
}

/// Run the binary against `profile` with a clean `XPST_*` environment, then the
/// caller's own variables.
fn run(profile: &Profile, argv: &[&str], env: &[(&str, &str)]) -> (i32, String) {
    let mut command = Command::new(binary());
    command
        .args(argv)
        .env("XPST_CONFIG_DIR", &profile.dir)
        .env("HOME", &profile.dir)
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
        .env("HOME", &profile.dir);
    for (name, value) in env {
        command.env(name, value);
    }
    let output = command.output().expect("run the binary");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// Every file under the profile, relative and sorted — the "nothing was
/// written" assertion.
fn tree(profile: &Profile) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if let Ok(relative) = path.strip_prefix(root) {
                out.push(relative.display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(&profile.dir, &profile.dir, &mut out);
    out.sort();
    out
}

fn seeded(name: &str) -> Profile {
    let profile = Profile::new(name);
    profile.write("config.yaml", ONE_DESTINATION_CONFIG);
    profile.write(
        "schedule.json",
        &DUE_ENTRY.replace("<PROFILE>", &profile.dir.display().to_string()),
    );
    profile.write("state.json", STATE);
    profile.write("downloads/clip1.mp4", &"x".repeat(64));
    profile.write("downloads/tiktok_111.mp4", &"x".repeat(64));
    profile
}

#[test]
fn a_bare_run_refuses_and_writes_nothing() {
    let profile = seeded("run");
    let before = tree(&profile);
    let (code, stdout) = run(&profile, &["run", "--json"], &[]);
    assert_eq!(code, 1, "a bare run must refuse: {stdout}");
    assert!(
        stdout.contains("LIVE_PUBLISH_DISABLED"),
        "the refusal names its code: {stdout}"
    );
    assert!(
        stdout.contains("XPST_ALLOW_LIVE_PUBLISH=1"),
        "the refusal names the switch: {stdout}"
    );
    assert!(
        stdout.contains("--dry-run"),
        "the refusal names the dry run: {stdout}"
    );
    assert_eq!(
        tree(&profile),
        before,
        "a refused run wrote into the profile"
    );
}

#[test]
fn the_switch_lets_the_same_run_through() {
    let profile = seeded("run-allowed");
    let (code, stdout) = run(
        &profile,
        &["run", "--json"],
        &[("XPST_ALLOW_LIVE_PUBLISH", "1")],
    );
    // The cycle runs: no source is configured, so it reports `no_new_videos`
    // and exits 0 — the guard is no longer in the way.
    assert_eq!(code, 0, "the switch must let the cycle run: {stdout}");
    assert!(
        stdout.contains("no_new_videos"),
        "the cycle's own verdict: {stdout}"
    );
    assert!(
        !stdout.contains("LIVE_PUBLISH_DISABLED"),
        "the guard must not fire with the switch set: {stdout}"
    );
}

#[test]
fn a_dry_run_needs_no_switch() {
    let profile = seeded("run-dry");
    let (code, stdout) = run(&profile, &["run", "--dry-run", "--json"], &[]);
    assert_eq!(code, 0, "a dry run is always allowed: {stdout}");
    assert!(
        stdout.contains("\"dry_run\": true"),
        "the dry-run document: {stdout}"
    );
}

#[test]
fn schedule_run_refuses_before_it_claims_anything() {
    let profile = seeded("schedule");
    let before = tree(&profile);
    let (code, stdout) = run(&profile, &["schedule", "run", "--json"], &[]);
    assert_eq!(code, 1, "a bare schedule run must refuse: {stdout}");
    assert!(stdout.contains("LIVE_PUBLISH_DISABLED"), "{stdout}");
    assert_eq!(
        tree(&profile),
        before,
        "a refused tick claimed or rewrote something"
    );
    // The entry is still `pending`: nothing was claimed.
    let store = std::fs::read_to_string(profile.path("schedule.json")).expect("the store");
    assert!(
        store.contains("\"status\": \"pending\""),
        "the due entry was claimed by a refused tick: {store}"
    );
}

#[test]
fn backfill_refuses_before_it_reads_the_state() {
    let profile = seeded("backfill");
    let before = tree(&profile);
    let (code, stdout) = run(&profile, &["backfill", "--json"], &[]);
    assert_eq!(code, 1, "a bare backfill must refuse: {stdout}");
    assert!(stdout.contains("LIVE_PUBLISH_DISABLED"), "{stdout}");
    assert_eq!(tree(&profile), before, "a refused backfill wrote something");
}

#[test]
fn failures_retry_refuses_before_it_resolves_the_target() {
    let profile = seeded("retry");
    let before = tree(&profile);
    let (code, stdout) = run(
        &profile,
        &[
            "failures",
            "retry",
            "tiktok:111",
            "--platform",
            "youtube",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 1, "a bare retry must refuse: {stdout}");
    assert!(stdout.contains("LIVE_PUBLISH_DISABLED"), "{stdout}");
    assert_eq!(tree(&profile), before, "a refused retry wrote something");
}

#[test]
fn watch_refuses_before_it_starts_the_loop() {
    let profile = seeded("watch");
    let before = tree(&profile);
    let (code, stdout) = run(&profile, &["watch"], &[]);
    assert_eq!(code, 1, "a bare watch must refuse: {stdout}");
    // `watch` has no `--json` in either engine, so the refusal is the sentence
    // (Rich-wrapped at 80 columns), not the code.
    assert!(
        stdout.contains("live publishing is disabled"),
        "the refusal sentence: {stdout}"
    );
    assert!(
        stdout.contains("XPST_ALLOW_LIVE_PUBLISH=1"),
        "the refusal names the switch: {stdout}"
    );
    assert!(
        !stdout.contains("watching every"),
        "the loop's banner must not print: {stdout}"
    );
    assert_eq!(tree(&profile), before, "a refused watch wrote something");
}

#[test]
fn a_false_spelling_still_refuses() {
    let profile = seeded("false-spelling");
    let (code, stdout) = run(
        &profile,
        &["run", "--json"],
        &[("XPST_ALLOW_LIVE_PUBLISH", "0")],
    );
    assert_eq!(code, 1, "`0` must not allow a live publish: {stdout}");
    assert!(stdout.contains("LIVE_PUBLISH_DISABLED"), "{stdout}");
}

// ── The pause is absolute ──────────────────────────────────────────────────
//
// The Dec 14 audit found the pause was not: the manual surfaces (`post`,
// `xpst_post`) never asked the live guard at all, and the pause itself was
// consulted inside the deferral *behind* the posting-window check, so a paused
// deployment published all day and refused only at night. These rows drive the
// real binary, so they pin the process-level behaviour rather than a decision
// table.

/// A profile whose `config.yaml` says `schedule.posting_paused: true`.
fn paused(name: &str) -> Profile {
    let profile = seeded(name);
    profile.write(
        "config.yaml",
        &format!("{ONE_DESTINATION_CONFIG}schedule:\n  posting_paused: true\n"),
    );
    profile
}

/// A text post request the manual surfaces accept: a caption and one
/// destination, no media file needed.
const POST_ARGS: [&str; 6] = [
    "post",
    "--text",
    "hello from the pause test",
    "--platforms",
    "bluesky",
    "--json",
];

#[test]
fn a_paused_deployment_refuses_a_manual_post_even_with_the_switch() {
    // The manual path used to exempt itself from the guard entirely, so a paused
    // deployment published through `xpst post` all day.
    let profile = paused("post-paused");
    let before = tree(&profile);
    let (code, stdout) = run(&profile, &POST_ARGS, &[("XPST_ALLOW_LIVE_PUBLISH", "1")]);
    assert_eq!(code, 1, "a paused post must refuse: {stdout}");
    assert!(
        stdout.contains("POSTING_PAUSED"),
        "the refusal names its code: {stdout}"
    );
    assert!(
        stdout.contains("posting is paused"),
        "the refusal says why: {stdout}"
    );
    assert_eq!(
        tree(&profile),
        before,
        "a refused post wrote into the profile"
    );
}

#[test]
fn a_paused_deployment_refuses_a_manual_post_inside_the_window() {
    // The clock is pinned INSIDE 08:00-23:00 local. Before the fix the window
    // check ran first and returned "publish", so the pause was never consulted.
    let profile = paused("post-paused-inside");
    let before = tree(&profile);
    let (code, stdout) = run(
        &profile,
        &POST_ARGS,
        &[
            ("XPST_ALLOW_LIVE_PUBLISH", "1"),
            ("XPST_NOW_MS", INSIDE_WINDOW_MS),
        ],
    );
    assert_eq!(
        code, 1,
        "a paused post inside the window must refuse: {stdout}"
    );
    assert!(stdout.contains("POSTING_PAUSED"), "{stdout}");
    assert_eq!(
        tree(&profile),
        before,
        "a refused post wrote into the profile"
    );
}

#[test]
fn an_unpaused_manual_post_without_the_switch_refuses() {
    // Gate L: `post` is a live surface, so it needs the switch like every other
    // one. It used to publish with no switch at all.
    let profile = seeded("post-no-switch");
    let before = tree(&profile);
    let (code, stdout) = run(&profile, &POST_ARGS, &[]);
    assert_eq!(code, 1, "a post with no switch must refuse: {stdout}");
    assert!(
        stdout.contains("LIVE_PUBLISH_DISABLED"),
        "the refusal names its code: {stdout}"
    );
    assert!(
        stdout.contains("XPST_ALLOW_LIVE_PUBLISH=1"),
        "the refusal names the switch: {stdout}"
    );
    assert_eq!(
        tree(&profile),
        before,
        "a refused post wrote into the profile"
    );
}

#[test]
fn a_paused_deployment_refuses_a_batch_run_even_with_the_switch() {
    let profile = paused("run-paused");
    let before = tree(&profile);
    let (code, stdout) = run(
        &profile,
        &["run", "--json"],
        &[("XPST_ALLOW_LIVE_PUBLISH", "1")],
    );
    assert_eq!(code, 1, "a paused run must refuse: {stdout}");
    assert!(stdout.contains("POSTING_PAUSED"), "{stdout}");
    assert_eq!(
        tree(&profile),
        before,
        "a refused run wrote into the profile"
    );
}

#[test]
fn a_paused_deployment_refuses_a_delete_even_with_the_switch() {
    // A delete is a live action: it reaches a real account exactly as a publish
    // does, so the pause covers it.
    let profile = paused("delete-paused");
    let before = tree(&profile);
    let (code, stdout) = run(
        &profile,
        &["delete", "tiktok:111", "--json"],
        &[("XPST_ALLOW_LIVE_PUBLISH", "1")],
    );
    assert_eq!(code, 1, "a paused delete must refuse: {stdout}");
    assert!(stdout.contains("POSTING_PAUSED"), "{stdout}");
    assert_eq!(
        tree(&profile),
        before,
        "a refused delete wrote into the profile"
    );
}

#[test]
fn a_delete_without_the_switch_refuses() {
    let profile = seeded("delete-no-switch");
    let before = tree(&profile);
    let (code, stdout) = run(&profile, &["delete", "tiktok:111", "--json"], &[]);
    assert_eq!(code, 1, "a delete with no switch must refuse: {stdout}");
    assert!(stdout.contains("LIVE_PUBLISH_DISABLED"), "{stdout}");
    // `C-16`: the sentence names the DELETE, not the publish. An operator who
    // typed `xpst delete` and read "live publishing is disabled" would have to
    // work out whether the guard understood the command.
    assert!(
        stdout.contains("live deleting is disabled"),
        "the refusal names the delete: {stdout}"
    );
    assert!(
        stdout.contains("nothing was deleted"),
        "the refusal says nothing was deleted: {stdout}"
    );
    assert_eq!(
        tree(&profile),
        before,
        "a refused delete wrote into the profile"
    );
}

#[test]
fn a_delete_dry_run_needs_no_switch_and_contacts_nothing() {
    let profile = seeded("delete-dry");
    let before = tree(&profile);
    let (code, stdout) = run(
        &profile,
        &["delete", "tiktok:111", "--dry-run", "--json"],
        &[],
    );
    assert_eq!(code, 0, "a delete dry run is always allowed: {stdout}");
    assert!(stdout.contains("\"dry_run\": true"), "{stdout}");
    assert_eq!(tree(&profile), before, "a dry run wrote into the profile");
}

#[test]
fn an_unpaused_delete_with_the_switch_but_no_confirmation_refuses() {
    // C10b: a live delete needs the explicit confirmation flag (`--yes`) on
    // top of LiveGuard. Without it the delete is refused before any adapter
    // is built, and the record is left alone.
    let profile = seeded("delete-live");
    let before = tree(&profile);
    let (code, stdout) = run(
        &profile,
        &["delete", "tiktok:111", "--json"],
        &[("XPST_ALLOW_LIVE_PUBLISH", "1")],
    );
    assert_eq!(code, 1, "an unconfirmed delete exits 1: {stdout}");
    assert!(stdout.contains("DELETE_CONFIRMATION_REQUIRED"), "{stdout}");
    assert_eq!(tree(&profile), before, "a refused delete rewrote state");
}

#[test]
fn a_confirmed_delete_reaches_the_adapter_path_and_reports_no_credential() {
    // C10b: with the switch AND `--yes`, the delete reaches the
    // credential-to-adapter path. The seeded profile carries no YouTube
    // credential, so the destination honestly reports DELETE_NOT_CONFIGURED
    // and the record stays untouched — the stub's DELETE_NOT_IMPLEMENTED is
    // gone because the wiring now exists.
    let profile = seeded("delete-live-confirmed");
    let before = tree(&profile);
    let (code, stdout) = run(
        &profile,
        &["delete", "tiktok:111", "--yes", "--json"],
        &[("XPST_ALLOW_LIVE_PUBLISH", "1")],
    );
    assert_eq!(code, 1, "a delete that removed nothing exits 1: {stdout}");
    assert!(stdout.contains("DELETE_NOT_CONFIGURED"), "{stdout}");
    assert!(!stdout.contains("DELETE_NOT_IMPLEMENTED"), "{stdout}");
    assert_eq!(
        tree(&profile),
        before,
        "a delete that did nothing rewrote state"
    );
}

/// 2026-12-04T16:00:00Z — 09:00 in America/Denver, INSIDE the 8-23 window.
const INSIDE_WINDOW_MS: &str = "1796400000000";
