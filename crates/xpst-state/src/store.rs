//! Durable storage for `state.json`: atomic replacement, cross-process
//! exclusion, and corruption that fails **closed**.
//!
//! Three properties, each of which exists because its absence is a data-loss or
//! a duplicate-publishing bug:
//!
//! * **Atomicity.** Every write goes to a uniquely named temporary file in the
//!   same directory, is `fsync`ed, then `rename`d over the target. A crash
//!   leaves either the entire old document or the entire new one; never a
//!   truncated file that parses as valid-but-empty.
//! * **Cross-process exclusion.** Every read-modify-write runs under an
//!   exclusive advisory lock on `.state.lock` — the *same path* the Python
//!   `StateStore` locks with `fcntl.flock`, so a Rust write and a Python write
//!   cannot interleave. Each mutation re-reads the document inside the critical
//!   section, so a peer's record cannot be overwritten by a stale snapshot.
//! * **Fail closed on corruption.** An unparseable file is an error, never a
//!   reset. This is the one behaviour worth being loud about: an empty state
//!   document means "nothing has ever been posted", so the next run publishes
//!   every video again. Refusing to proceed costs one investigation; resetting
//!   costs the account.
//!
//! The Python engine recovers a corrupt file from `backups/state_*.json`. This
//! crate deliberately does not: picking a backup is a policy decision about
//! which history to believe, and silently adopting an older document can
//! re-post exactly as badly as an empty one. It reports the damage and leaves
//! the file alone so the operator (or the Python engine, which owns the
//! backup rotation) can decide.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fd_lock::RwLock;
use serde_json::Value;

use crate::model::{Health, State, SCHEMA_VERSION};

/// The document. Same file name, same directory as the Python engine.
pub const STATE_FILE_NAME: &str = "state.json";
/// The advisory lock. Same path the Python `StateStore` uses, so the two
/// implementations exclude each other rather than each keeping a private lock
/// that excludes nobody.
pub const LOCK_FILE_NAME: &str = ".state.lock";

/// Sanity bound. `state.json` holds one row per published video; a document
/// past this size is not a state file, it is either corruption or an attack on
/// memory. Refusing is cheaper than parsing it.
const MAX_STATE_BYTES: u64 = 64 * 1024 * 1024;

/// Errors from the state layer.
///
/// Messages mirror the strings the read path already produced, because `xpst
/// doctor` prints them.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("State file not found: {path}")]
    NotFound { path: String },

    #[error("Invalid JSON in {path}: {message}")]
    InvalidJson { path: String, message: String },

    #[error(
        "Unsupported state schema version {version} in {path} (this engine reads v{supported})"
    )]
    UnsupportedVersion {
        path: String,
        version: u64,
        supported: u64,
    },

    #[error("State file {path} is not a JSON object")]
    NotAnObject { path: String },

    #[error("Failed to read {path}: {message}")]
    Io { path: String, message: String },

    #[error(
        "State file {path} is corrupted ({message}); refusing to read or write it. \
         An empty state file would re-post every video, so nothing was reset — \
         restore the file or let the Python engine recover it from backups/"
    )]
    Corrupt { path: String, message: String },

    #[error(
        "State file {path} is schema v{found}, older than v{supported}; refusing to \
         rewrite it. Run the Python engine once to migrate it, or move the file aside"
    )]
    LegacySchema {
        path: String,
        found: u64,
        supported: u64,
    },

    #[error("State file {path} is {bytes} bytes, above the {limit} byte limit")]
    TooLarge {
        path: String,
        bytes: u64,
        limit: u64,
    },

    #[error("Failed to lock {path}: {message}")]
    Lock { path: String, message: String },
}

/// A state document on disk, plus the lock that guards it.
#[derive(Debug)]
pub struct StateFile {
    path: PathBuf,
    lock_path: PathBuf,
    state: State,
}

impl StateFile {
    /// Open (or create) the state document in `dir`.
    ///
    /// A missing file is a fresh install: an empty v2 document is used, and
    /// nothing is written until the first mutation. An existing file that
    /// cannot be trusted is an error — see [`StateError::Corrupt`].
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StateError> {
        let dir = dir.as_ref().to_path_buf();
        // Python's `StateStore` creates the directory on init; a state manager
        // that refused to run on a first install would fail where Python works.
        fs::create_dir_all(&dir).map_err(|err| StateError::Io {
            path: dir.display().to_string(),
            message: err.to_string(),
        })?;
        let mut file = Self {
            path: dir.join(STATE_FILE_NAME),
            lock_path: dir.join(LOCK_FILE_NAME),
            state: State::new(),
        };
        let path = file.path.clone();
        file.locked(|state| {
            *state = read_state_file(&path)?;
            Ok(())
        })?;
        Ok(file)
    }

    /// The document path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The in-memory document, as of the last read or write by this instance.
    pub fn state(&self) -> &State {
        &self.state
    }

    /// Re-read the document under a shared lock, so a peer process's write is
    /// visible. Corruption is reported, never papered over.
    pub fn refresh(&mut self) -> Result<&State, StateError> {
        let path = self.path.clone();
        self.locked(|state| {
            *state = read_state_file(&path)?;
            Ok(())
        })?;
        Ok(&self.state)
    }

    /// Apply `mutate` to the freshest on-disk document and persist it.
    ///
    /// The read happens *inside* the critical section: a mutation is never
    /// applied to a snapshot taken before another process wrote, which is the
    /// lost-update failure this lock exists to prevent.
    pub fn update<T>(&mut self, mutate: impl FnOnce(&mut State) -> T) -> Result<T, StateError> {
        let path = self.path.clone();
        self.locked(|state| {
            *state = read_state_file(&path)?;
            let out = mutate(state);
            write_atomic(&path, state)?;
            Ok(out)
        })
    }

    /// Persist the current in-memory document without applying a change.
    ///
    /// The shipped engine ends several commands with `self.state.save()`, so a
    /// command that changed nothing still materialises `state.json`; the CLI's
    /// `backfill`, `failures retry` and `schedule run` call this to reproduce
    /// that. (The parity harness also used it to prove a Python-written document
    /// survived a Rust read/write cycle; the harness was removed in M0.2.)
    pub fn save(&mut self) -> Result<(), StateError> {
        let path = self.path.clone();
        self.locked(|state| {
            write_atomic(&path, state)?;
            Ok(())
        })
    }

    /// Run `op` with the document locked exclusively and freshly loaded.
    fn locked<T>(
        &mut self,
        op: impl FnOnce(&mut State) -> Result<T, StateError>,
    ) -> Result<T, StateError> {
        let lock_path = self.lock_path.clone();
        with_exclusive_lock(&lock_path, || op(&mut self.state))
    }
}

/// Run `op` while holding the exclusive advisory lock at `lock_path`.
///
/// The same primitive (an `flock(LOCK_EX)` on unix) and the same file the
/// Python `StateStore` locks, so a Rust writer and a Python writer exclude each
/// other. Exposed because every durable side document this crate owns — the
/// state file and the per-plan journals — has to take the same kind of lock.
///
/// Generic over the caller's error so a layer above can keep its own error type:
/// the lock failures are handed over through `E: From<StateError>`, and nothing
/// is swallowed.
pub fn with_exclusive_lock<T, E>(
    lock_path: &Path,
    op: impl FnOnce() -> Result<T, E>,
) -> Result<T, E>
where
    E: From<StateError>,
{
    // The lock file lives beside the document it guards, and that directory may
    // not exist yet on a first write.
    if let Some(dir) = lock_path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir)
                .map_err(|err| StateError::Lock {
                    path: lock_path.display().to_string(),
                    message: err.to_string(),
                })
                .map_err(E::from)?;
        }
    }
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|err| StateError::Lock {
            path: lock_path.display().to_string(),
            message: err.to_string(),
        })
        .map_err(E::from)?;
    let mut lock = RwLock::new(lock_file);
    // Blocking exclusive lock: the kernel queues us behind a peer and releases it
    // if that peer dies, so there is no stale-lock timeout to tune.
    let guard = lock
        .write()
        .map_err(|err| StateError::Lock {
            path: lock_path.display().to_string(),
            message: err.to_string(),
        })
        .map_err(E::from)?;
    let out = op();
    // Drop the guard (unlock) before returning; `blockwise` is not needed
    // because nothing here re-enters the lock.
    drop(guard);
    out
}

/// Read and validate one state document.
///
/// Missing file → an empty v2 document. Present but untrustworthy → an error.
pub fn read_state_file(path: &Path) -> Result<State, StateError> {
    let display = path.display().to_string();
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(State::new()),
        Err(err) => {
            return Err(StateError::Io {
                path: display,
                message: err.to_string(),
            })
        }
    };
    if metadata.len() > MAX_STATE_BYTES {
        return Err(StateError::TooLarge {
            path: display,
            bytes: metadata.len(),
            limit: MAX_STATE_BYTES,
        });
    }
    let bytes = fs::read(path).map_err(|err| StateError::Io {
        path: display.clone(),
        message: err.to_string(),
    })?;
    let text = String::from_utf8(bytes).map_err(|err| StateError::Corrupt {
        path: display.clone(),
        message: format!("not valid UTF-8: {err}"),
    })?;
    parse_state_document(&text, &display)
}

/// Parse a document string, validating the schema version before trusting it.
pub fn parse_state_document(text: &str, path: &str) -> Result<State, StateError> {
    if text.trim().is_empty() {
        return Err(StateError::Corrupt {
            path: path.to_string(),
            message: "file is empty".to_string(),
        });
    }
    let root: Value = serde_json::from_str(text).map_err(|err| StateError::Corrupt {
        path: path.to_string(),
        message: err.to_string(),
    })?;
    if !root.is_object() {
        return Err(StateError::NotAnObject {
            path: path.to_string(),
        });
    }
    match root.get("version") {
        None => {
            return Err(StateError::LegacySchema {
                path: path.to_string(),
                found: 1,
                supported: SCHEMA_VERSION,
            })
        }
        Some(value) => {
            let version = value.as_u64().ok_or_else(|| StateError::Corrupt {
                path: path.to_string(),
                message: format!("version is {value}, not a schema number"),
            })?;
            if version > SCHEMA_VERSION {
                return Err(StateError::UnsupportedVersion {
                    path: path.to_string(),
                    version,
                    supported: SCHEMA_VERSION,
                });
            }
            if version < SCHEMA_VERSION {
                return Err(StateError::LegacySchema {
                    path: path.to_string(),
                    found: version,
                    supported: SCHEMA_VERSION,
                });
            }
        }
    }
    // The `health` section's own key order, before the typed struct flattens it.
    let health_order: Vec<String> = root
        .get("health")
        .and_then(Value::as_object)
        .map(|health| health.keys().cloned().collect())
        .unwrap_or_default();
    // The ROOT key order, for the same reason: the shipped `_store.update`
    // mutates the raw dict, so a file that predates `content_hashes` keeps it at
    // the END (`_ensure_state_keys`'s `setdefault`) rather than in
    // `_empty_state`'s position.
    let root_order: Vec<String> = root
        .as_object()
        .map(|document| document.keys().cloned().collect())
        .unwrap_or_default();
    let mut state: State = serde_json::from_value(root).map_err(|err| StateError::Corrupt {
        path: path.to_string(),
        message: err.to_string(),
    })?;
    state.key_order = root_order;
    state.health.key_order = health_order.clone();
    // The shipped `StateStore` writes `health` as `platforms, sources,
    // total_processed, last_check, last_wake_check` (`_empty_state`), and the
    // typed `Health` declares them in that order — but a `serde(flatten)` map is
    // serialised BEFORE the struct's own fields, so a document that came through
    // this type would put `last_error` (and any other unmodelled key) first.
    // Rebuilding the section from the FILE's own key order is what keeps a
    // `state.json` the engine rewrote byte-identical to the one Python wrote.
    let mut health = serde_json::Map::new();
    for key in [
        "platforms",
        "sources",
        "total_processed",
        "last_check",
        "last_wake_check",
    ] {
        if let Some(value) = serde_json::to_value(&state.health)
            .ok()
            .and_then(|health| health.get(key).cloned())
        {
            health.insert(key.to_string(), value);
        }
    }
    if let Ok(Value::Object(extra)) = serde_json::to_value(&state.health) {
        for (key, value) in extra {
            if !health.contains_key(&key) {
                health.insert(key, value);
            }
        }
    }
    if let Ok(mut parsed) = serde_json::from_value::<Health>(Value::Object(health)) {
        parsed.key_order = health_order;
        state.health = parsed;
    }
    // `StateStore._load` ends with `_ensure_state_keys(state)`, so the in-memory
    // document always carries `version`/`posted_videos`/`content_hashes` and a
    // `health` section always carries `sources` — appended LAST, because
    // `setdefault` only appends. `save()` writes that document, which is how a
    // batch attempt that publishes nothing still materialises a `state.json`
    // whose legacy `health` section has gained `sources` at the END.
    state.ensure_state_keys();
    Ok(state)
}

/// Serialise and atomically replace `path`.
///
/// Temp file + `fsync` + `rename` + directory `fsync`. The temp file is created
/// in the destination directory (a rename across filesystems is not atomic) and
/// is removed if anything before the rename fails, so a disk-full write cannot
/// leave litter behind.
///
/// **The bytes are `json.dump`'s, not `serde_json::to_vec`'s.** The shipped
/// `StateStore._atomic_write` writes
/// `json.dump(state, tmp, default=str, ensure_ascii=False)` — Python's default
/// `", "` / `": "` separators and raw UTF-8. `serde_json::to_vec` emits
/// `{"version":2,...}` with no spaces, so every `state.json` this engine wrote
/// was a different document from the one the shipped engine writes for the same
/// facts: a reader diffing the two files saw a whole-file difference, and the
/// local-surface rows could not see it because `assert_files_match` only ran on
/// `json`-compare rows (those rows were removed with the parity harness in
/// M0.2). The key order is the document's own (`preserve_order`),
/// so only the separators and the escaping change.
fn write_atomic(path: &Path, state: &State) -> Result<(), StateError> {
    let display = path.display().to_string();
    let value = serde_json::to_value(state).map_err(|err| StateError::Io {
        path: display.clone(),
        message: format!("could not serialise state: {err}"),
    })?;
    let text =
        xpst_config::python_style_json_compact_utf8(&value).map_err(|err| StateError::Io {
            path: display,
            message: format!("could not render state: {err}"),
        })?;
    write_atomic_bytes(path, text.as_bytes())
}

/// Atomically replace `path` with `payload`.
///
/// Temp file + `fsync` + `rename` + directory `fsync`. The temp file is created
/// in the destination directory (a rename across filesystems is not atomic) and
/// is removed if anything before the rename fails, so a disk-full write cannot
/// leave litter behind.
///
/// **Concurrent writers of the same target never fail each other.** The temp
/// name is unique per *call* (pid + a process-wide counter + a nanosecond
/// stamp), and the rename always names the file this call actually created. An
/// earlier version retried `create_new` with a second name but then renamed the
/// FIRST one over the target: when two writers in one process picked the same
/// nanosecond, the loser's rename hit `ENOENT` because the winner had already
/// moved that name away, and the caller reported "could not create its config
/// file". The counter is what makes the collision impossible rather than
/// unlikely — two calls in the same process cannot share a suffix even if the
/// clock does not advance between them.
///
/// **The file is owner-only (0600) on Unix.** Every document this primitive
/// writes — `state.json`, `schedule.json`, the publish-job ledger — carries
/// account details, captions and media paths, and the shipped Python engine
/// writes all of them 0600 (`tempfile.NamedTemporaryFile` is 0600, and
/// `write_text_atomic` chmods explicitly). Creating the temp file with the
/// process umask instead would publish them world-readable on a default 022
/// host, which is a privacy regression, not a cosmetic difference.
pub fn write_atomic_bytes(path: &Path, payload: &[u8]) -> Result<(), StateError> {
    let display = path.display().to_string();
    let dir = path.parent().ok_or_else(|| StateError::Io {
        path: display.clone(),
        message: "state path has no parent directory".to_string(),
    })?;
    fs::create_dir_all(dir).map_err(|err| StateError::Io {
        path: display.clone(),
        message: err.to_string(),
    })?;
    let file_name = path.file_name().map_or_else(
        || STATE_FILE_NAME.to_owned(),
        |name| name.to_string_lossy().to_string(),
    );

    // The name this call created, and therefore the only name it may rename.
    // `None` until the create succeeds, so the cleanup below can never remove a
    // peer's temp file.
    let mut created: Option<PathBuf> = None;
    let result = (|| -> std::io::Result<()> {
        // A temp name that already exists is a leftover from a crashed writer
        // (or a peer that picked the same suffix). Retrying with a fresh suffix
        // is what keeps two concurrent writers from failing each other with
        // `AlreadyExists` — the lock serialises the common case, but the config
        // materialisation path takes no lock at all.
        let (tmp_path, mut file) = loop {
            let candidate = temp_path(dir, &file_name);
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&candidate) {
                Ok(file) => {
                    created = Some(candidate.clone());
                    break (candidate, file);
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        };
        file.write_all(payload)?;
        // Durability of the bytes must precede the rename, or a power loss can
        // leave the new name pointing at zero-filled blocks.
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        sync_dir(dir);
        Ok(())
    })();

    if let Err(err) = result {
        if let Some(tmp_path) = created {
            let _ = fs::remove_file(tmp_path);
        }
        return Err(StateError::Io {
            path: display,
            message: err.to_string(),
        });
    }
    Ok(())
}

/// A per-call unique suffix. Two writers in the same process must not pick the
/// same temp name; the lock serialises them in practice, but a crashed writer's
/// leftover must never collide with a live one.
fn unique_suffix() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0)
}

/// The temp name for one write attempt: `<file>.tmp.<pid>.<sequence>.<nanos>`.
///
/// The sequence is a process-wide counter, so two calls in the same process get
/// different names even when the clock does not advance between them — the
/// nanosecond stamp alone is not enough, because two threads can read the same
/// value and a coarse clock can hand two calls the same tick. The pid keeps
/// separate processes apart.
fn temp_path(dir: &Path, file_name: &str) -> PathBuf {
    dir.join(format!(
        "{file_name}.tmp.{}.{}.{}",
        std::process::id(),
        next_temp_sequence(),
        unique_suffix()
    ))
}

/// A process-wide monotonic counter, so two calls in the same process get
/// different temp names even when the clock does not advance between them.
fn next_temp_sequence() -> u64 {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

/// Best-effort directory fsync so the rename itself is durable. Failure is not
/// an error: some filesystems refuse to fsync a directory, and the rename has
/// already happened.
fn sync_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xpst-state-{label}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_missing_file_is_a_fresh_document_not_an_error() {
        let dir = temp_dir("missing");
        let state = read_state_file(&dir.join(STATE_FILE_NAME)).unwrap();
        assert_eq!(state.version, SCHEMA_VERSION);
        assert!(state.posted_videos.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// `StateStore._ensure_state_keys` is a LOAD-time `setdefault`: a legacy
    /// `health` section gains `sources` at the END, and a root document that
    /// predates `content_hashes` gains it last too.
    ///
    /// The shipped `save()` writes the in-memory document `_load()` produced, so
    /// a batch attempt that publishes nothing still materialises a `state.json`
    /// whose legacy `health` section has gained `sources` — and the key is
    /// APPENDED, never inserted at the schema's position.
    #[test]
    fn a_legacy_health_section_gains_sources_at_the_end() {
        let dir = temp_dir("legacy-health");
        let path = dir.join(STATE_FILE_NAME);
        // A pre-`sources` document: `health` has no `sources`, and the root has
        // no `content_hashes`.
        fs::write(
            &path,
            r#"{"version": 2, "posted_videos": {}, "health": {"total_processed": 0, "platforms": {}}}"#,
        )
        .unwrap();
        let state = read_state_file(&path).unwrap();
        assert_eq!(
            state.health.key_order,
            vec![
                "total_processed".to_string(),
                "platforms".to_string(),
                "sources".to_string()
            ],
            "`sources` is appended, never inserted at the schema's position"
        );
        assert_eq!(
            state.key_order,
            vec![
                "version".to_string(),
                "posted_videos".to_string(),
                "health".to_string(),
                "content_hashes".to_string()
            ],
            "`content_hashes` is appended after the keys the file carried"
        );
        // A document that already carries both keeps its own order.
        fs::write(
            &path,
            r#"{"version": 2, "posted_videos": {}, "content_hashes": {}, "health": {"platforms": {}, "sources": {}, "total_processed": 0}}"#,
        )
        .unwrap();
        let state = read_state_file(&path).unwrap();
        assert_eq!(
            state.health.key_order,
            vec![
                "platforms".to_string(),
                "sources".to_string(),
                "total_processed".to_string()
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_leaves_no_temporary_files_behind() {
        let dir = temp_dir("tmpfiles");
        let path = dir.join(STATE_FILE_NAME);
        let mut state = State::new();
        state.content_hashes.insert("h".into(), "v".into());
        write_atomic(&path, &state).unwrap();
        write_atomic(&path, &state).unwrap();
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The temp name is unique per CALL, not per clock tick.
    ///
    /// This is the property the nanosecond stamp alone could not give: two threads
    /// can read the same value, and a coarse clock can hand two calls the same
    /// tick. The counter makes a same-process collision impossible, so the
    /// `AlreadyExists` retry is a leftover-from-a-crash path rather than the thing
    /// that keeps concurrent writers apart.
    ///
    /// Proven by generating names from many threads at once and asserting the set
    /// has no duplicates — the pre-fix name (pid + nanos, no counter) collides
    /// under exactly this load, which is what the M0.2 worker observed.
    #[test]
    fn temp_names_are_unique_per_call_not_per_clock_tick() {
        let dir = temp_dir("temp-names");
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let barrier = Arc::clone(&barrier);
            let dir = dir.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                (0..500)
                    .map(|_| temp_path(&dir, STATE_FILE_NAME))
                    .collect::<Vec<_>>()
            }));
        }
        let mut names = Vec::new();
        for handle in handles {
            names.extend(handle.join().expect("name generator thread panicked"));
        }
        assert_eq!(names.len(), 8 * 500);
        let unique: std::collections::BTreeSet<_> = names.iter().collect();
        assert_eq!(
            unique.len(),
            names.len(),
            "two calls picked the same temp name: {} names, {} unique",
            names.len(),
            unique.len()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_file_is_corruption_not_an_empty_state() {
        let dir = temp_dir("empty");
        let path = dir.join(STATE_FILE_NAME);
        fs::write(&path, "").unwrap();
        let err = read_state_file(&path).unwrap_err();
        assert!(matches!(err, StateError::Corrupt { .. }), "{err:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
