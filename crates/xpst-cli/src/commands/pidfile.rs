//! The single-instance guard (`src/xpst/utils/pidfile.py`).
//!
//! `run`, `watch` and `serve` all take the same lock file (`<config>/xpst.pid`)
//! so two of them cannot post at once. The OS-level advisory lock is the source
//! of truth and is released by the kernel when the holding process dies, so a
//! pidfile left by a crash never blocks a new acquire — the file is rewritten
//! with the new pid.
//!
//! **Why `flock` and not a lock file's existence.** A lock file that exists is
//! not a lock: a crashed process leaves one behind, and treating it as a blocker
//! would wedge every later run. `flock(LOCK_EX | LOCK_NB)` answers "is a live
//! process holding this inode" and nothing else, which is exactly the question.
//!
//! The workspace forbids `unsafe`, so the lock is taken through `rustix`'s safe
//! `flock` wrapper rather than `libc`. On Windows there is no `flock`; the guard
//! degrades to "no lock" and says so in its own docs, because a Windows build
//! that silently claims exclusivity it does not have is worse than one that
//! admits it.

use std::fs::File;
use std::path::{Path, PathBuf};

/// The lock file name, shared with the shipped engine.
pub const PIDFILE_NAME: &str = "xpst.pid";

/// A held pidfile lock. Released on drop.
pub struct Pidfile {
    path: PathBuf,
    file: Option<File>,
}

impl Pidfile {
    /// `PidfileLock.acquire()`: take the lock, or report the live holder.
    ///
    /// The error sentence is the shipped `PidfileLockError`'s, so a caller can
    /// print it verbatim after its own `Another xPST instance is already
    /// running.` prefix.
    pub fn acquire(config_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(config_dir)
            .map_err(|error| format!("cannot create {}: {error}", config_dir.display()))?;
        let path = config_dir.join(PIDFILE_NAME);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsFd;
            match rustix::fs::flock(
                file.as_fd(),
                rustix::fs::FlockOperation::NonBlockingLockExclusive,
            ) {
                Ok(()) => {}
                Err(_) => {
                    return Err(format!(
                        "Another xPST instance is running (lock file: {})",
                        path.display()
                    ));
                }
            }
        }

        // We hold the lock: write our pid and start time over any stale content.
        //
        // The document is `json.dumps({"pid": …, "started_at":
        // datetime.now().isoformat()})`: LOCAL wall clock, no offset, and
        // `isoformat()` emits the fractional part only when the microsecond
        // field is non-zero. `%.6f` would always emit six digits, which is a
        // different string for the same instant.
        let metadata = format!(
            "{{\"pid\": {}, \"started_at\": \"{}\"}}",
            std::process::id(),
            local_isoformat_now()
        );
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut handle = &file;
            let _ = handle.set_len(0);
            let _ = handle.seek(SeekFrom::Start(0));
            let _ = handle.write_all(metadata.as_bytes());
            let _ = handle.sync_all();
        }

        Ok(Self {
            path,
            file: Some(file),
        })
    }

    /// The lock file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Pidfile {
    fn drop(&mut self) {
        // `PidfileLock.release()`: unlock, close, then remove the file **only
        // if the recorded pid is still ours**. A concurrently-acquired pidfile
        // (another process that took the lock between our unlock and our
        // unlink) must never be clobbered — removing its file would let a third
        // instance take a fresh inode while the second still holds the old one.
        if let Some(file) = self.file.take() {
            drop(file);
            if recorded_pid(&self.path) == Some(std::process::id()) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// The `pid` the lock file records, or `None` when it is absent/unparseable.
///
/// `PidfileLock.get_running_info()`: a missing file, an empty file and a
/// document without a numeric `pid` all answer `None` (Python's `except
/// (json.JSONDecodeError, OSError)` swallows the same three).
fn recorded_pid(path: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(path).ok()?;
    if text.is_empty() {
        return None;
    }
    let document: serde_json::Value = serde_json::from_str(&text).ok()?;
    let pid = document.get("pid")?;
    // `info.get("pid") == os.getpid()` compares the JSON value to an int, so a
    // string `"1234"` is NOT a match even when it names us.
    pid.as_u64().and_then(|value| u32::try_from(value).ok())
}

/// `datetime.now().isoformat()`: local wall clock, no offset, microseconds only
/// when non-zero.
fn local_isoformat_now() -> String {
    let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
    let micros = now.subsec_nanosecond() / 1_000;
    let base = now.strftime("%Y-%m-%dT%H:%M:%S").to_string();
    if micros == 0 {
        base
    } else {
        format!("{base}.{micros:06}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_acquire_is_refused_while_the_first_is_held() {
        let dir = std::env::temp_dir().join(format!("xpst-pidfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let first = Pidfile::acquire(&dir).expect("first acquire");
        let second = Pidfile::acquire(&dir);
        assert!(
            second.is_err(),
            "a live holder must refuse a second acquire"
        );
        drop(first);
        // Released: a new acquire succeeds and rewrites the file.
        let third = Pidfile::acquire(&dir).expect("acquire after release");
        drop(third);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_pidfile_does_not_block() {
        let dir = std::env::temp_dir().join(format!("xpst-pidfile-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join(PIDFILE_NAME), "{\"pid\": 999999}").expect("stale file");
        let guard = Pidfile::acquire(&dir).expect("a stale file is not a lock");
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `acquire` writes `{"pid": <ours>, "started_at": <local isoformat>}` and
    /// `release` removes the file — the shipped `PidfileLock` pair.
    #[test]
    fn acquire_writes_our_pid_and_release_removes_the_file() {
        let dir = std::env::temp_dir().join(format!("xpst-pidfile-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(PIDFILE_NAME);
        {
            let guard = Pidfile::acquire(&dir).expect("acquire");
            assert_eq!(guard.path(), path.as_path());
            let text = std::fs::read_to_string(&path).expect("the lock file is written");
            let document: serde_json::Value = serde_json::from_str(&text).expect("json");
            assert_eq!(
                document["pid"].as_u64(),
                Some(u64::from(std::process::id())),
                "the file records our pid: {text}"
            );
            // `datetime.now().isoformat()`: `YYYY-MM-DDTHH:MM:SS[.ffffff]`, no
            // offset. A `Z` or a `+00:00` here would be a different document.
            let stamp = document["started_at"].as_str().expect("started_at");
            assert!(
                stamp.len() == 19 || stamp.len() == 26,
                "isoformat() emits microseconds only when non-zero, got {stamp:?}"
            );
            assert!(
                !stamp.contains('+') && !stamp.ends_with('Z'),
                "isoformat() of a naive datetime carries no offset, got {stamp:?}"
            );
        }
        assert!(
            !path.exists(),
            "release removes the lock file it owns: {}",
            path.display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `release()` removes the file only when the recorded pid is still ours.
    ///
    /// A second instance that took the lock between our unlock and our unlink
    /// rewrites the file with its own pid; removing it would let a third
    /// instance lock a fresh inode while the second still holds the old one.
    #[test]
    fn release_leaves_a_pidfile_that_names_another_process() {
        let dir = std::env::temp_dir().join(format!("xpst-pidfile-foreign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(PIDFILE_NAME);
        let guard = Pidfile::acquire(&dir).expect("acquire");
        // Simulate the concurrent acquire: the file now names someone else.
        std::fs::write(
            &path,
            "{\"pid\": 1, \"started_at\": \"2026-01-01T00:00:00\"}",
        )
        .expect("rewrite");
        drop(guard);
        assert!(
            path.exists(),
            "a pidfile naming another process must survive our release"
        );
        assert_eq!(recorded_pid(&path), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A corrupt or empty pidfile is not a lock either — `get_running_info()`
    /// swallows the parse error and answers `None`, so `release` removes it.
    #[test]
    fn a_corrupt_pidfile_is_recovered() {
        let dir = std::env::temp_dir().join(format!("xpst-pidfile-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(PIDFILE_NAME);
        for body in [
            "",
            "not json",
            "{\"started_at\": \"x\"}",
            "{\"pid\": \"1234\"}",
        ] {
            std::fs::write(&path, body).expect("seed");
            assert_eq!(recorded_pid(&path), None, "body {body:?}");
            let guard = Pidfile::acquire(&dir).expect("a corrupt file is not a lock");
            drop(guard);
            assert!(!path.exists(), "body {body:?} is removed on release");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
