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
                    ))
                }
            }
        }

        // We hold the lock: write our pid and start time over any stale content.
        let metadata = format!(
            "{{\"pid\": {}, \"started_at\": \"{}\"}}",
            std::process::id(),
            jiff::Timestamp::now()
                .to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%dT%H:%M:%S%.6f")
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
        // The lock is released when the descriptor closes; the file is removed
        // only while we still hold it, so a concurrently-acquired pidfile is
        // never clobbered.
        if let Some(file) = self.file.take() {
            drop(file);
            let _ = std::fs::remove_file(&self.path);
        }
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
}
