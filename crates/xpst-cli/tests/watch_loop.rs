//! `xpst run` / `xpst watch` — the pidfile guard and the watch loop's policy.
//!
//! The `run` and `watch` documents are held to the shipped Python CLI by the
//! `run_*` / `watch_*` rows of the local-surface fixture (deleted with the
//! parity harness in M0.2), including the pidfile refusal and its Rich
//! wrapping. This file pins the properties a byte row structurally cannot:
//!
//! * **the pidfile is acquired and released** — a one-shot `run` must leave no
//!   `xpst.pid` behind, and a `watch` must hold it for the whole loop and drop
//!   it on exit;
//! * **a second concurrent invocation is refused** — the shipped
//!   `PidfileLockError` sentence and exit 1, against a live holder;
//! * **Ctrl+C stops the loop** — the shipped `time.sleep` is interrupted by the
//!   signal and the loop prints `Stopped by user`; a Rust `thread::sleep` is
//!   not, so this is the guard for the interrupt channel;
//! * **a failed iteration does not end the loop** — the shipped `except
//!   Exception` prints `Error: <e>` and sleeps a flat 60 s, so the loop is
//!   still alive (and still interruptible) a minute later.
//!
//! Everything runs against a scratch profile with a scripted `yt-dlp`; no
//! network, no real account, and `~/.xpst` is never touched. The loop's output
//! goes to FILES rather than pipes so the test can read it while the child is
//! still running.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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

/// The profile's `config.yaml`: one connected destination (YouTube, no
/// credential) and one configured source (TikTok, the scripted `yt-dlp`).
fn config_yaml(dir: &Path) -> String {
    [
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
        "    username: someone".to_string(),
    ]
    .join("\n")
        + "\n"
}

struct Profile {
    dir: PathBuf,
}

impl Profile {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("xpst-watch-loop-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).expect("scratch profile");
        std::fs::create_dir_all(dir.join("downloads")).expect("downloads");
        std::fs::write(dir.join("config.yaml"), config_yaml(&dir)).expect("config");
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

    fn pidfile(&self) -> PathBuf {
        self.dir.join("xpst.pid")
    }

    fn state(&self) -> Value {
        let text = std::fs::read_to_string(self.dir.join("state.json"))
            .expect("the cycle must write state.json");
        serde_json::from_str(&text).expect("state.json is JSON")
    }

    /// The binary, configured for this profile, with the pinned environment.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xpst"));
        command
            .args(args)
            .env("XPST_CONFIG_DIR", &self.dir)
            .env("HOME", &self.dir)
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .env("XPST_NOW_MS", INSIDE_WINDOW_MS.to_string())
            // The live-publish guard is off by default; these tests are about
            // the guard and the loop, so they opt in explicitly (the refusal
            // itself is pinned by `tests/live_guard.rs`).
            .env("XPST_ALLOW_LIVE_PUBLISH", "1")
            .env("XPST_YTDLP_PATH", self.dir.join("bin/yt-dlp"))
            .env("XPST_FFPROBE_PATH", self.dir.join("bin/ffprobe"))
            .env("XPST_FFMPEG_PATH", self.dir.join("bin/ffmpeg"));
        // The replay must not inherit an operator's own overrides.
        for name in [
            "XPST_X_AUTH_MODE",
            "XPST_AUTH_STATUS_LIVE",
            "XPST_MCP_ALLOW_MUTATIONS",
        ] {
            command.env_remove(name);
        }
        command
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

/// A `watch` child whose output goes to files, killed if the test panics.
struct Watch {
    child: Child,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl Watch {
    fn spawn(profile: &Profile, args: &[&str]) -> Self {
        let stdout = profile.dir.join("watch.stdout");
        let stderr = profile.dir.join("watch.stderr");
        let child = profile
            .command(args)
            .stdout(Stdio::from(
                std::fs::File::create(&stdout).expect("stdout file"),
            ))
            .stderr(Stdio::from(
                std::fs::File::create(&stderr).expect("stderr file"),
            ))
            .spawn()
            .expect("the watch binary starts");
        Self {
            child,
            stdout,
            stderr,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn out(&self) -> String {
        std::fs::read_to_string(&self.stdout).unwrap_or_default()
    }

    fn err(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    /// Wait until the loop has taken the pidfile (or fail after `budget`).
    fn wait_for_pidfile(&mut self, profile: &Profile, budget: Duration) {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if profile.pidfile().exists() {
                return;
            }
            if let Some(status) = self.child.try_wait().expect("poll the loop") {
                panic!(
                    "the watch exited before taking the pidfile: {status:?}\nstdout: {}\nstderr: {}",
                    self.out(),
                    self.err()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "the watch never took the pidfile at {}\nstdout: {}",
            profile.pidfile().display(),
            self.out()
        );
    }

    /// Wait until the loop's stdout contains `needle`.
    fn wait_for_output(&mut self, needle: &str, budget: Duration) {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if self.out().contains(needle) {
                return;
            }
            if let Some(status) = self.child.try_wait().expect("poll the loop") {
                panic!(
                    "the loop exited while waiting for {needle:?}: {status:?}\nstdout: {}\nstderr: {}",
                    self.out(),
                    self.err()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "the loop never printed {needle:?} within {budget:?}\nstdout: {}\nstderr: {}",
            self.out(),
            self.err()
        );
    }

    /// `kill -INT`, the way a terminal delivers Ctrl+C.
    fn interrupt(&self) {
        let status = Command::new("kill")
            .arg("-INT")
            .arg(self.pid().to_string())
            .status()
            .expect("kill -INT");
        assert!(status.success(), "kill -INT failed: {status:?}");
    }

    /// Wait for the loop to exit, returning `(code, stdout, stderr)`.
    fn finish(mut self, budget: Duration) -> (Option<i32>, String, String) {
        let deadline = Instant::now() + budget;
        loop {
            match self.child.try_wait().expect("poll the loop") {
                Some(_) => break,
                None if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!(
                        "the loop did not exit within {budget:?} of the interrupt\nstdout: {}",
                        self.out()
                    );
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        let code = self.child.wait().expect("reap the loop").code();
        (code, self.out(), self.err())
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A one-shot `run` takes the pidfile and releases it: no `xpst.pid` survives.
#[test]
fn a_run_releases_the_pidfile_it_took() {
    let profile = Profile::new("run-release");
    let output = profile
        .command(&["run", "--json"])
        .output()
        .expect("the binary runs");
    assert_eq!(
        output.status.code(),
        Some(1),
        "a run whose only destination has no credential exits 1: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !profile.pidfile().exists(),
        "a one-shot run must not leave {} behind",
        profile.pidfile().display()
    );
}

/// A second invocation while a live holder owns the lock is refused with the
/// shipped sentence and exit 1.
#[test]
fn a_concurrent_invocation_is_refused_while_the_loop_holds_the_lock() {
    let profile = Profile::new("concurrent");
    let mut watch = Watch::spawn(&profile, &["watch", "--interval", "1"]);
    watch.wait_for_pidfile(&profile, Duration::from_secs(20));

    let refused = profile
        .command(&["run", "--json"])
        .output()
        .expect("the binary runs");
    assert_eq!(
        refused.status.code(),
        Some(1),
        "a run against a live watch is refused: {}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let stdout = String::from_utf8_lossy(&refused.stdout);
    assert!(
        stdout.contains("Another xPST instance is already running."),
        "the shipped refusal sentence, got {stdout:?}"
    );
    // The sentence is wrapped at the console width, so the path can be split
    // across lines; compare with the wrapping removed. A break replaces a
    // space, so the newline becomes a space rather than vanishing.
    let unwrapped = stdout.replace('\n', " ");
    assert!(
        unwrapped.contains(&format!("lock file: {}", profile.pidfile().display())),
        "the refusal names the lock file, got {stdout:?}"
    );

    // The holder is untouched by the refused attempt.
    assert!(
        profile.pidfile().exists(),
        "the refused run must not remove the holder's pidfile"
    );
    watch.interrupt();
    let (code, stdout, stderr) = watch.finish(Duration::from_secs(20));
    assert_eq!(
        code,
        Some(0),
        "Ctrl+C is a clean exit: {stdout:?} {stderr:?}"
    );
}

/// Ctrl+C stops the loop promptly, prints `Stopped by user`, releases the
/// pidfile and leaves the cycle stamps behind.
#[test]
fn ctrl_c_stops_the_loop_and_releases_the_pidfile() {
    let profile = Profile::new("ctrl-c");
    let mut watch = Watch::spawn(&profile, &["watch", "--interval", "1"]);
    watch.wait_for_pidfile(&profile, Duration::from_secs(20));
    // Let one cycle run so the stamps exist before the interrupt.
    watch.wait_for_output("Next check in", Duration::from_secs(30));
    watch.interrupt();
    let (code, stdout, stderr) = watch.finish(Duration::from_secs(20));

    assert_eq!(
        code,
        Some(0),
        "Ctrl+C is a clean exit: {stdout:?} {stderr:?}"
    );
    assert!(
        stdout.contains("Stopped by user"),
        "the shipped `Stopped by user` line, got {stdout:?}"
    );
    assert!(
        !profile.pidfile().exists(),
        "the loop releases the pidfile on exit: {}",
        profile.pidfile().display()
    );

    let state = profile.state();
    assert!(
        state["health"]["last_check"].is_string(),
        "a watch tick stamps last_check: {state}"
    );
    assert!(
        state["health"]["last_wake_check"].is_string(),
        "a watch tick stamps last_wake_check: {state}"
    );
}

/// A cycle that raises does not end the loop: the shipped `except Exception`
/// prints `Error: <e>` and sleeps a flat 60 s, and the loop is still
/// interruptible during that sleep.
///
/// The failure is forced by making `state.json` a DIRECTORY: the cycle's own
/// `StateManager::open` then fails, which is the shipped `try:` block's
/// exception. Without the interrupt channel the process would sit out the full
/// 60 s, so the 20 s budget is the guard.
#[test]
fn a_failed_cycle_retries_after_a_minute_and_stays_interruptible() {
    let profile = Profile::new("failed-cycle");
    std::fs::create_dir_all(profile.dir.join("state.json")).expect("state.json as a directory");

    let mut watch = Watch::spawn(&profile, &["watch", "--interval", "1"]);
    watch.wait_for_pidfile(&profile, Duration::from_secs(20));
    // The shipped `except Exception` line, printed before the 60 s sleep.
    watch.wait_for_output("Error: ", Duration::from_secs(40));
    // The loop is now in its 60 s retry sleep; Ctrl+C must still stop it.
    watch.interrupt();
    let (code, stdout, stderr) = watch.finish(Duration::from_secs(20));

    assert_eq!(
        code,
        Some(0),
        "Ctrl+C during the retry sleep is a clean exit: {stdout:?} {stderr:?}"
    );
    assert!(
        stdout.contains("Stopped by user"),
        "the loop was still running when the interrupt arrived, got {stdout:?}"
    );
    assert!(
        !profile.pidfile().exists(),
        "the loop releases the pidfile on exit"
    );
}
