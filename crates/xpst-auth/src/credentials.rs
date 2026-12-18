//! The encrypted credential store the Python engine writes.
//!
//! `src/xpst/utils/credentials.py::CredentialStore` keeps every credential in
//! `<config dir>/credentials/<key>.enc`, encrypted with Fernet (AES-128-CBC +
//! HMAC-SHA256) under a key derived by scrypt from a per-install random secret
//! and salt (`credentials/.fallback_secret`, `credentials/.fallback_salt`).
//!
//! **This is the profile-path credential store.** It is the only Rust store
//! that reads and writes `<config dir>/credentials/`, because it is the only one
//! whose format the shipped Python engine can read back. The Argon2id store
//! Argon2id file store writes the same directory in a different envelope and
//! cannot read a Python-written entry; it stays in that crate for its own
//! tests, but nothing on the profile path opens it
//! (`docs/technical/rust-provider-integration-design.md` §2.1).
//!
//! The Rust engine reads this store (`byo status` reports which platforms have
//! an app, `chat platforms` reports whether a YouTube token exists), writes it
//! (`store`/`store_json`, used by the connect paths and by the round-trip
//! guard) and deletes from it (`byo clear`).
//!
//! Three behaviours are load-bearing:
//!
//! * **An unreadable credential is `None`, not an error.** Python logs a warning
//!   and reports the credential as absent, because a rotated fallback secret or
//!   a file written by another install must send the operator to re-auth, not
//!   crash a status command.
//! * **The keyring is not consulted.** Python's store is keyring-first only when
//!   `XPST_USE_KEYRING=1` is set (it is opt-in, and off by default because a
//!   non-code-signed macOS CLI prompts on every access). When the variable is
//!   set the Rust engine reports the file store only, which is a documented
//!   divergence: `byo status` would miss a credential that lives in the OS
//!   keychain. `keyring_enabled()` exposes the flag so a caller can say so.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha2::Sha256;

/// scrypt cost factors, from `credentials.py` (`_SCRYPT_N`/`_R`/`_P`).
const SCRYPT_LOG_N: u8 = 14;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
/// Derived key length in bytes (`length=32`).
const KEY_LEN: usize = 32;

/// Characters a credential key may not contain: the key becomes a file name.
///
/// Rule-for-rule Python's `_UNSAFE_KEY_CHARS` (`<>:"/\|?*`), so a key the
/// Python engine refuses is refused here too.
const UNSAFE_KEY_CHARS: [char; 9] = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

/// Bytes of the per-install fallback secret (`_SECRET_BYTES`).
const SECRET_BYTES: usize = 32;
/// Bytes of the per-install salt (`_SALT_BYTES`).
const SALT_BYTES: usize = 16;

/// Short backoff schedule when a key-material read observes fewer than the
/// expected number of bytes (a transient torn read while a non-atomic peer
/// finishes writing). Normal complete reads and `NotFound` misses never sleep.
const MATERIAL_READ_RETRY_DELAYS: &[Duration] = &[
    Duration::from_millis(1),
    Duration::from_millis(2),
    Duration::from_millis(5),
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(40),
    Duration::from_millis(80),
];

/// Backoff between key-material read attempts: the schedule and how to wait.
///
/// Production waits with [`std::thread::sleep`]. Tests inject a `wait` that
/// drives the peer writer deterministically (a channel handshake) instead of
/// racing it on the wall clock: a `sleep(10ms)` writer thread can be starved
/// past the whole retry budget under a loaded test binary, which made the
/// transient-torn test a ~30% flake.
struct MaterialReadRetry<'a> {
    delays: &'a [Duration],
    wait: &'a dyn Fn(Duration),
}

impl MaterialReadRetry<'static> {
    /// The production schedule: real sleeps, [`MATERIAL_READ_RETRY_DELAYS`].
    fn production() -> Self {
        Self {
            delays: MATERIAL_READ_RETRY_DELAYS,
            wait: &std::thread::sleep,
        }
    }
}

/// Bounded retries when a peer that won exclusive creation removes its file
/// before this caller can read it back.
const LOAD_OR_CREATE_MAX_ATTEMPTS: usize = 4;

/// The per-install secret file, beside the entries (`_secret_file`).
pub const SECRET_FILE: &str = ".fallback_secret";
/// The per-install KDF salt file, beside the entries (`_salt_file`).
pub const SALT_FILE: &str = ".fallback_salt";

/// Why an entry that exists could not be read.
///
/// Deliberately not `Option`: a caller that reports to a human has to say
/// whether the fix is "connect the account" or "repair the store", and the two
/// are different sentences. Nothing here carries secret material — only a path
/// and a cipher/KDF complaint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The entry exists but the key material that decrypts it does not.
    ///
    /// This is the state a profile is in when the entries were copied from
    /// another install, or when `.fallback_secret`/`.fallback_salt` were
    /// removed. Creating fresh material would silently make every existing
    /// entry undecryptable, so it is reported instead.
    MissingKeyMaterial {
        /// The entry that could not be decrypted.
        path: PathBuf,
    },
    /// The entry exists and the material is there, but decryption failed.
    Unreadable {
        /// The entry that could not be decrypted.
        path: PathBuf,
        /// What the cipher or the KDF said.
        detail: String,
    },
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingKeyMaterial { path } => write!(
                f,
                "{} exists but the key material that decrypts it ({SECRET_FILE} + {SALT_FILE}) \
                 is missing, and reading must not create it",
                path.display()
            ),
            Self::Unreadable { path, detail } => {
                write!(f, "{} could not be decrypted: {detail}", path.display())
            }
        }
    }
}

impl std::error::Error for ReadError {}

/// The file-backed half of `CredentialStore`.
#[derive(Debug, Clone)]
pub struct CredentialStore {
    dir: PathBuf,
}

impl CredentialStore {
    /// A store rooted at `<config_dir>/credentials`.
    pub fn new(config_dir: impl AsRef<Path>) -> Self {
        Self {
            dir: config_dir.as_ref().join("credentials"),
        }
    }

    /// The credentials directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// True when a credential file exists for `key`.
    pub fn contains(&self, key: &str) -> bool {
        self.path_for(key).is_some_and(|path| path.exists())
    }

    /// `CredentialStore.retrieve()`: the decrypted value, or `None`.
    ///
    /// `None` covers "not stored", "unreadable key", "wrong fallback secret"
    /// and "corrupt file" — the same four cases Python folds into `None`.
    pub fn retrieve(&self, key: &str) -> Option<String> {
        self.retrieve_checked(key).ok().flatten()
    }

    /// [`Self::retrieve`], but keeping "stored and unreadable" distinct from
    /// "nothing stored".
    ///
    /// A status surface has to tell those apart: the first is fixed by
    /// repairing the store (or re-authenticating), the second by connecting the
    /// account. `retrieve` folds them together because that is what Python's
    /// `CredentialStore.retrieve()` does; a caller that reports to a human uses
    /// this one.
    ///
    /// `Ok(None)` means the entry is absent — including a key that could never
    /// have been written, which Python also reports as absent.
    pub fn retrieve_checked(&self, key: &str) -> Result<Option<String>, ReadError> {
        let Some(path) = self.path_for(key) else {
            return Ok(None);
        };
        let token = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(ReadError::Unreadable {
                    path,
                    detail: error.to_string(),
                })
            }
        };
        let retry = MaterialReadRetry::production();
        let secret = match read_existing_material(&self.dir.join(SECRET_FILE), SECRET_BYTES, &retry)
        {
            Ok(ReadMaterial::Complete(bytes)) => bytes,
            Ok(ReadMaterial::Absent) => return Err(ReadError::MissingKeyMaterial { path }),
            Err(detail) => return Err(ReadError::Unreadable { path, detail }),
        };
        let salt = match read_existing_material(&self.dir.join(SALT_FILE), SALT_BYTES, &retry) {
            Ok(ReadMaterial::Complete(bytes)) => bytes,
            Ok(ReadMaterial::Absent) => return Err(ReadError::MissingKeyMaterial { path }),
            Err(detail) => return Err(ReadError::Unreadable { path, detail }),
        };
        let derived = derive_key(&secret, &salt).map_err(|detail| ReadError::Unreadable {
            path: path.clone(),
            detail,
        })?;
        let plaintext =
            fernet_decrypt(&derived, &token).map_err(|detail| ReadError::Unreadable {
                path: path.clone(),
                detail,
            })?;
        String::from_utf8(plaintext)
            .map(Some)
            .map_err(|_| ReadError::Unreadable {
                path,
                detail: "decrypted payload is not UTF-8".to_string(),
            })
    }

    /// The per-install secret and salt, when **both** already exist.
    ///
    /// Read-only on purpose: [`Self::store`] and [`Self::ensure_material`]
    /// create the material on first use, and a status command must not leave a
    /// different profile behind than the one it inspected. `None` therefore
    /// means "this store has never been written by either engine", not "the
    /// material is broken".
    pub fn key_material(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        let secret = std::fs::read(self.dir.join(SECRET_FILE)).ok()?;
        let salt = std::fs::read(self.dir.join(SALT_FILE)).ok()?;
        Some((secret, salt))
    }

    /// `CredentialStore.delete()` for the file half: true when a file was
    /// removed.
    pub fn delete(&self, key: &str) -> bool {
        let Some(path) = self.path_for(key) else {
            return false;
        };
        std::fs::remove_file(path).is_ok()
    }

    /// `CredentialStore.list_keys()`: the stored keys, sorted.
    ///
    /// Python globs `*.enc` and skips the keyring index; the file name is the
    /// key, so a key that could never have been written cannot appear here.
    pub fn list_keys(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut keys: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                let key = name.strip_suffix(".enc")?;
                if key == "_keyring_index" {
                    return None;
                }
                Some(key.to_string())
            })
            .collect();
        keys.sort();
        keys
    }

    /// `CredentialStore.__init__`'s eager key materialization.
    ///
    /// Python derives the fallback Fernet key in the constructor, so merely
    /// *constructing* a store creates `credentials/` (0700) and, on first use,
    /// the per-install secret and salt. The Rust store is lazy — `retrieve()`
    /// reads the material and creates nothing — which is the right default for
    /// a read-only command, but it means a command that mirrors Python's
    /// constructor has to ask for the same side effect explicitly or leave a
    /// different profile behind. `disconnect` is such a command: Python's
    /// `disconnect_platform()` builds a `CredentialStore` before it looks at any
    /// key, so a disconnect on a fresh profile still leaves the material.
    pub fn ensure_material(&self) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|error| error.to_string())?;
        restrict_dir(&self.dir);
        self.load_or_create(SECRET_FILE, SECRET_BYTES)?;
        self.load_or_create(SALT_FILE, SALT_BYTES)?;
        Ok(())
    }

    /// `CredentialStore.store()` for the file half: encrypt and write `value`.
    ///
    /// The fallback secret and salt are created on first use, exactly as Python
    /// does, so a store written here is readable by the shipped engine and vice
    /// versa. The write is atomic and owner-only (`0600`), and a key that could
    /// never be a file name is refused rather than silently renamed.
    pub fn store(&self, key: &str, value: &str) -> Result<(), String> {
        let path = self.path_for(key).ok_or_else(|| {
            format!("credential key {key:?} cannot be stored: it becomes a file name")
        })?;
        std::fs::create_dir_all(&self.dir).map_err(|error| error.to_string())?;
        restrict_dir(&self.dir);
        let secret = self.load_or_create(SECRET_FILE, SECRET_BYTES)?;
        let salt = self.load_or_create(SALT_FILE, SALT_BYTES)?;
        let derived = derive_key(&secret, &salt)?;
        let token = fernet_encrypt(&derived, value.as_bytes())?;
        write_secret(&path, &token)
    }

    /// `CredentialStore.store_json()`: `json.dumps(data)` under `key`.
    pub fn store_json(&self, key: &str, data: &serde_json::Value) -> Result<(), String> {
        self.store(
            key,
            &serde_json::to_string(data).map_err(|error| error.to_string())?,
        )
    }

    /// `CredentialStore.retrieve_json()`: the parsed value, or `None`.
    pub fn retrieve_json(&self, key: &str) -> Option<serde_json::Value> {
        let text = self.retrieve(key)?;
        serde_json::from_str(&text).ok()
    }

    /// Read `name` from the credentials directory, creating it with `len` random
    /// bytes when absent (`_load_or_create_secret_material`).
    ///
    /// Creation is strictly non-clobbering and validates the material length:
    ///
    /// * Only `ErrorKind::NotFound` triggers creation. Any other read error
    ///   (such as `PermissionDenied` or `IsADirectory`) is returned immediately
    ///   so a transient or permission failure can never overwrite existing key
    ///   material and brick stored `.enc` entries.
    /// * A file with fewer than `len` bytes is retried briefly in case a
    ///   concurrent non-atomic writer is mid-write; if it remains truncated or
    ///   has an unexpected length, an error is returned rather than deriving a
    ///   key from torn bytes or overwriting the file.
    /// * Publishing uses an atomic temp-file + `fsync` + `hard_link` so peers
    ///   never see a torn file and the loser of a race yields without
    ///   overwriting. When the filesystem does not support hard links, the
    ///   fallback uses `OpenOptions::create_new(true)` (mode `0600`) rather
    ///   than a clobbering `rename`, so a create landing between a load miss
    ///   and a write still yields to the winner and never clobbers its key.
    fn load_or_create(&self, name: &str, len: usize) -> Result<Vec<u8>, String> {
        self.load_or_create_with(
            name,
            len,
            publish_exclusive,
            &MaterialReadRetry::production(),
            || {},
        )
    }

    /// [`Self::load_or_create`] with injectable publisher, retry schedule and
    /// wait, and pre-publish hook so races (create landing between load miss
    /// and publish, hard-link-unsupported fallback, transient torn reads) can
    /// be driven deterministically in tests.
    fn load_or_create_with(
        &self,
        name: &str,
        len: usize,
        mut publish: impl FnMut(&Path, &[u8]) -> Result<PublishOutcome, PublishError>,
        retry: &MaterialReadRetry<'_>,
        mut before_publish: impl FnMut(),
    ) -> Result<Vec<u8>, String> {
        let path = self.dir.join(name);
        for _ in 0..LOAD_OR_CREATE_MAX_ATTEMPTS {
            match read_existing_material(&path, len, retry)? {
                ReadMaterial::Complete(existing) => return Ok(existing),
                ReadMaterial::Absent => {}
            }

            let mut material = vec![0u8; len];
            getrandom::fill(&mut material).map_err(|error| format!("no OS entropy: {error}"))?;

            before_publish();

            let outcome = match publish(&path, &material) {
                Ok(outcome) => outcome,
                Err(PublishError::HardLinkUnsupported) => {
                    publish_exclusive_create_new(&path, &material)?
                }
                Err(PublishError::Io(error)) => return Err(error),
            };

            match outcome {
                PublishOutcome::Created => return Ok(material),
                PublishOutcome::AlreadyExists => {
                    match read_existing_material(&path, len, retry)? {
                        ReadMaterial::Complete(existing) => return Ok(existing),
                        ReadMaterial::Absent => {
                            // The peer that won the race removed its file
                            // before we could read it (for instance, cleanup
                            // after a failed write); retry creation.
                            continue;
                        }
                    }
                }
            }
        }
        Err(format!(
            "could not load or create {} after {LOAD_OR_CREATE_MAX_ATTEMPTS} attempts",
            path.display()
        ))
    }

    /// `<dir>/<key>.enc`, or `None` for a key that could never have been
    /// written (Python refuses those at write time, so "absent" is the honest
    /// answer rather than an error).
    fn path_for(&self, key: &str) -> Option<PathBuf> {
        if key.is_empty()
            || key != key.trim()
            || key
                .chars()
                .any(|ch| UNSAFE_KEY_CHARS.contains(&ch) || (ch as u32) < 0x20)
        {
            return None;
        }
        Some(self.dir.join(format!("{key}.enc")))
    }
}

/// True when the Python engine would consult the OS keychain
/// (`XPST_USE_KEYRING=1`, and not overridden by `XPST_NO_KEYRING`).
///
/// The Rust store reads files only, so a caller that reports credential state
/// should say so when this is true.
pub fn keyring_enabled() -> bool {
    let truthy = |name: &str| {
        std::env::var(name)
            .map(|value| matches!(value.to_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false)
    };
    !truthy("XPST_NO_KEYRING") && truthy("XPST_USE_KEYRING")
}

/// scrypt(secret, salt, N=2^14, r=8, p=1, dkLen=32).
fn derive_key(secret: &[u8], salt: &[u8]) -> Result<[u8; KEY_LEN], String> {
    let params = scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, KEY_LEN)
        .map_err(|err| format!("invalid scrypt parameters: {err}"))?;
    let mut output = [0u8; KEY_LEN];
    scrypt::scrypt(secret, salt, &params, &mut output)
        .map_err(|err| format!("scrypt failed: {err}"))?;
    Ok(output)
}

/// Encrypt one Fernet token: `version(1) || timestamp(8) || iv(16) ||
/// ciphertext || hmac(32)`, base64url with padding.
///
/// The mirror of [`fernet_decrypt`], and the reason a credential written by the
/// Rust engine is readable by the shipped Python store: same version byte, same
/// big-endian timestamp, same AES-128-CBC/PKCS7 body and the same HMAC-SHA256
/// over everything before it.
fn fernet_encrypt(key: &[u8; KEY_LEN], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let mut iv = [0u8; 16];
    getrandom::fill(&mut iv).map_err(|err| format!("no OS entropy for the IV: {err}"))?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    fernet_encrypt_with(key, plaintext, &iv, timestamp)
}

/// [`fernet_encrypt`] with the IV and timestamp supplied.
///
/// Exists so the checked-in round-trip fixture can pin the exact bytes the
/// shipped Python store reads back (`tests/round_trip.rs`, captured by
/// `xtask/scripts/capture_credential_round_trip.py` before the parity harness
/// was removed in M0.2). Production writes go
/// through [`CredentialStore::store`], which draws both from the OS — a
/// deterministic IV is a fixture tool, never a runtime path.
#[doc(hidden)]
pub fn seal_deterministic(
    secret: &[u8],
    salt: &[u8],
    plaintext: &[u8],
    iv: [u8; 16],
    timestamp: u64,
) -> Result<Vec<u8>, String> {
    let derived = derive_key(secret, salt)?;
    fernet_encrypt_with(&derived, plaintext, &iv, timestamp)
}

/// The Fernet body, with the IV and timestamp already chosen.
fn fernet_encrypt_with(
    key: &[u8; KEY_LEN],
    plaintext: &[u8],
    iv: &[u8; 16],
    timestamp: u64,
) -> Result<Vec<u8>, String> {
    let (signing_key, encryption_key) = key.split_at(16);

    let mut buffer = vec![0u8; plaintext.len() + 16];
    buffer[..plaintext.len()].copy_from_slice(plaintext);
    let written = Aes128CbcEnc::new_from_slices(encryption_key, iv)
        .map_err(|err| format!("bad AES key/iv: {err}"))?
        .encrypt_padded_mut::<Pkcs7>(&mut buffer, plaintext.len())
        .map_err(|err| format!("padding error: {err}"))?
        .len();
    buffer.truncate(written);

    let mut signed = Vec::with_capacity(1 + 8 + 16 + buffer.len() + 32);
    signed.push(0x80);
    signed.extend_from_slice(&timestamp.to_be_bytes());
    signed.extend_from_slice(iv);
    signed.extend_from_slice(&buffer);

    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(signing_key)
        .map_err(|err| format!("bad signing key: {err}"))?;
    mac.update(&signed);
    signed.extend_from_slice(&mac.finalize().into_bytes());
    Ok(base64::engine::general_purpose::URL_SAFE
        .encode(&signed)
        .into_bytes())
}

/// Write secret material atomically with `0600` (`_write_secret_file`).
///
/// Temp file in the destination directory, `fsync`, then rename — a failure
/// partway through leaves the previous file intact instead of truncating a
/// credential to zero bytes.
///
/// **The temp name is unique per call, not per clock tick.** It used to be
/// `.{name}.tmp.{pid}.{nanos}`, which two calls in one process collide on
/// whenever the clock does not advance between them: the loser's `create_new`
/// then fails `AlreadyExists` and the credential write is lost outright. The
/// name now carries a process-wide counter as well as the pid and the stamp, so
/// a same-process collision is impossible rather than unlikely, and an
/// `AlreadyExists` (a leftover from a crashed writer, or a peer process) is
/// retried with a fresh name instead of failing the write.
///
/// **The rename and the cleanup only ever name the file this call created.**
/// `created` stays `None` until `create_new` succeeds, so a failure can never
/// remove a peer's temp file.
fn write_secret(path: &Path, data: &[u8]) -> Result<(), String> {
    write_secret_with_names(path, data, temp_path)
}

/// `write_secret` with an injectable temp-name generator.
///
/// The generator is a parameter so the `AlreadyExists` retry branch can be
/// driven deterministically: a test hands in a generator that returns a name
/// already on disk for its first call, and the write must still succeed. With
/// the real generator the collision is a race, so a test that waited for one
/// would be a flake with a comment.
fn write_secret_with_names(
    path: &Path,
    data: &[u8],
    mut next_name: impl FnMut(&Path, &str) -> PathBuf,
) -> Result<(), String> {
    use std::io::Write as _;

    let dir = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "credential".to_string());

    // The name this call created, and therefore the only name it may rename or
    // remove. `None` until the create succeeds.
    let mut created: Option<PathBuf> = None;
    let result = (|| -> std::io::Result<()> {
        // A temp name that already exists is a leftover from a crashed writer
        // (or a peer process that picked the same suffix). Retrying with a
        // fresh suffix is what keeps two concurrent writers from failing each
        // other with `AlreadyExists`.
        let (tmp, mut file) = loop {
            let candidate = next_name(dir, &name);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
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
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        file.write_all(data)?;
        // Durability of the bytes must precede the rename, or a power loss can
        // leave the new name pointing at zero-filled blocks.
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        sync_dir(dir);
        Ok(())
    })();

    if let Err(error) = result {
        if let Some(tmp) = created {
            let _ = std::fs::remove_file(tmp);
        }
        return Err(error.to_string());
    }
    Ok(())
}

/// A per-call unique temp name beside `path`.
///
/// `.{name}.tmp.{pid}.{sequence}.{nanos}` — the same `.{name}.tmp.` shape the
/// Python engine writes (`_write_secret_file`), so a leftover is recognisable
/// to both implementations.
fn temp_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(
        ".{name}.tmp.{}.{}.{}",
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

/// Nanoseconds since the Unix epoch, or `0` when the clock reads before it.
fn unique_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default()
}

/// Outcome of reading a key-material file (`.fallback_secret` / `.fallback_salt`).
enum ReadMaterial {
    /// The file does not exist (`ErrorKind::NotFound`).
    Absent,
    /// The file exists and has the exact expected byte length.
    Complete(Vec<u8>),
}

/// Read an existing key-material file, distinguishing missing (`Absent`) from
/// unreadable or truncated/corrupt (`Err`).
///
/// If the file exists with fewer than `expected_len` bytes, it may be an
/// in-flight write from a non-atomic peer (or the `create_new` fallback on a
/// filesystem without hard links). Retry briefly according to `retry.delays`
/// before reporting truncation; complete files and `NotFound` misses never
/// sleep.
fn read_existing_material(
    path: &Path,
    expected_len: usize,
    retry: &MaterialReadRetry<'_>,
) -> Result<ReadMaterial, String> {
    for attempt in 0..=retry.delays.len() {
        match std::fs::read(path) {
            Ok(bytes) if bytes.len() == expected_len => return Ok(ReadMaterial::Complete(bytes)),
            Ok(bytes) if bytes.len() < expected_len => {
                if attempt < retry.delays.len() {
                    (retry.wait)(retry.delays[attempt]);
                    continue;
                }
                return Err(format!(
                    "{} is truncated or partially written (expected {expected_len} bytes, found {})",
                    path.display(),
                    bytes.len()
                ));
            }
            Ok(bytes) => {
                return Err(format!(
                    "{} has unexpected length (expected {expected_len} bytes, found {})",
                    path.display(),
                    bytes.len()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ReadMaterial::Absent);
            }
            Err(error) => {
                return Err(format!("could not read {}: {error}", path.display()));
            }
        }
    }
    unreachable!("retry loop always returns on its final iteration")
}

/// Outcome of an exclusive publish attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishOutcome {
    /// This call created `path` with complete synced bytes.
    Created,
    /// Another writer published `path` first; this call yielded without overwriting.
    AlreadyExists,
}

/// Why [`publish_exclusive`] failed.
#[derive(Debug)]
enum PublishError {
    /// The filesystem refused `hard_link` because hard links are unsupported.
    HardLinkUnsupported,
    /// Any other I/O error (directory creation, temp file open/write/sync, etc.).
    Io(String),
}

/// True when a `hard_link` error means the filesystem does not support hard
/// links (e.g. FAT/exFAT/FUSE returning `EOPNOTSUPP`, `ENOSYS`, or `EPERM`
/// even in a writable directory where temp-file creation already succeeded).
fn is_hard_link_unsupported(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
    )
}

/// Publish `data` at `path` only if nothing is there yet.
///
/// Returns `Ok(PublishOutcome::Created)` when this call created the file and
/// `Ok(PublishOutcome::AlreadyExists)` when another writer got there first. The
/// content is fully written and synced before the link, so a reader that sees
/// `path` always sees complete bytes.
///
/// The temp name comes from `temp_path`, the same per-call unique generator
/// `write_secret` uses, and an occupied name is retried with a fresh one. Both
/// halves are load-bearing: a pid+nanos name collides between threads of one
/// process, so without the counter the loser's `create_new` fails
/// `AlreadyExists`; without the retry that failure is fatal to the write. Only
/// `AlreadyExists` from the *link* means a peer published first — that is the
/// one case where this call must yield, and it must yield without overwriting.
fn publish_exclusive(path: &Path, data: &[u8]) -> Result<PublishOutcome, PublishError> {
    publish_exclusive_with_names(path, data, temp_path)
}

/// `publish_exclusive` with an injectable name generator, so the retry and the
/// yield are both driven deterministically instead of by thread timing.
fn publish_exclusive_with_names(
    path: &Path,
    data: &[u8],
    mut next_name: impl FnMut(&Path, &str) -> PathBuf,
) -> Result<PublishOutcome, PublishError> {
    use std::io::Write as _;

    let dir = path
        .parent()
        .ok_or_else(|| PublishError::Io(format!("{} has no parent directory", path.display())))?;
    std::fs::create_dir_all(dir).map_err(|error| PublishError::Io(error.to_string()))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "credential".to_string());

    let (tmp, mut file) = loop {
        let candidate = next_name(dir, &name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(PublishError::Io(error.to_string())),
        }
    };
    let written = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(|error| error.to_string());
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(PublishError::Io(error));
    }

    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => {
            sync_dir(dir);
            Ok(PublishOutcome::Created)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(PublishOutcome::AlreadyExists)
        }
        Err(error) if is_hard_link_unsupported(&error) => Err(PublishError::HardLinkUnsupported),
        Err(error) => Err(PublishError::Io(error.to_string())),
    }
}

/// Exclusive-create fallback for filesystems that do not support `hard_link`.
///
/// Uses `OpenOptions::create_new(true)` (mode `0600` on Unix) so an existing
/// file is NEVER overwritten, even if a peer created `path` between our load
/// miss and this open. On write/sync failure the partially written file this
/// call created is removed so it does not leave a torn file behind.
fn publish_exclusive_create_new(path: &Path, data: &[u8]) -> Result<PublishOutcome, String> {
    use std::io::Write as _;

    let dir = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Ok(PublishOutcome::AlreadyExists);
        }
        Err(error) => return Err(error.to_string()),
    };

    // Best-effort exclusive lock while writing bytes; some filesystems that
    // lack hard links also lack advisory locks, so `Unsupported` is non-fatal.
    let _ = file.lock();
    let written = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(|error| error.to_string());
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    sync_dir(dir);
    Ok(PublishOutcome::Created)
}

/// Best-effort directory fsync so a rename or link is durable across power
/// loss. Failure is non-fatal: some filesystems refuse to fsync a directory,
/// and the directory entry is already in place.
fn sync_dir(dir: &Path) {
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}

/// Keep the credentials directory owner-only (`0700`).
fn restrict_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Decrypt one Fernet token.
///
/// Layout: `version(1) || timestamp(8) || iv(16) || ciphertext || hmac(32)`.
/// The HMAC is verified before anything is decrypted, so a tampered file is
/// rejected rather than fed to the cipher.
fn fernet_decrypt(key: &[u8; KEY_LEN], token: &[u8]) -> Result<Vec<u8>, String> {
    let token = token.trim_ascii();
    let raw = base64::engine::general_purpose::URL_SAFE
        .decode(token)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(token))
        .map_err(|err| format!("token is not base64url: {err}"))?;
    if raw.len() < 1 + 8 + 16 + 32 {
        return Err("token is too short".to_string());
    }
    if raw[0] != 0x80 {
        return Err(format!("unsupported Fernet version {:#04x}", raw[0]));
    }
    let (signed, signature) = raw.split_at(raw.len() - 32);
    let (signing_key, encryption_key) = key.split_at(16);

    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(signing_key)
        .map_err(|err| format!("bad signing key: {err}"))?;
    mac.update(signed);
    mac.verify_slice(signature)
        .map_err(|_| "HMAC mismatch (wrong fallback secret or corrupt file)".to_string())?;

    let iv = &signed[9..25];
    let ciphertext = &signed[25..];
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err("ciphertext is not a whole number of AES blocks".to_string());
    }
    let mut buffer = ciphertext.to_vec();
    let plaintext = Aes128CbcDec::new_from_slices(encryption_key, iv)
        .map_err(|err| format!("bad AES key/iv: {err}"))?
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .map_err(|err| format!("padding error: {err}"))?;
    Ok(plaintext.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A token produced by the shipped Python store, with the secret and salt
    /// that produced it. Captured with `xtask/scripts/capture_credential_fixture.py`
    /// (removed with the parity harness in M0.2), so the fixture is frozen.
    const FIXTURE: &str = include_str!("../tests/fixtures/credential_store.json");

    fn fixture() -> serde_json::Value {
        serde_json::from_str(FIXTURE).expect("fixture is JSON")
    }

    /// The fixture stores the KDF material as hex: a base64 blob under a key
    /// called `secret` is indistinguishable from a leaked credential to a
    /// secret scanner, and the values are synthetic.
    fn decode_hex(text: &str) -> Vec<u8> {
        assert!(
            text.len().is_multiple_of(2),
            "hex fixture value has an odd length"
        );
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).expect("hex byte"))
            .collect()
    }

    fn store_from_fixture(name: &str) -> (CredentialStore, PathBuf) {
        let document = fixture();
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        let credentials = dir.join("credentials");
        std::fs::create_dir_all(&credentials).unwrap();
        std::fs::write(
            credentials.join(".fallback_secret"),
            decode_hex(document["kdf_material_hex"].as_str().unwrap()),
        )
        .unwrap();
        std::fs::write(
            credentials.join(".fallback_salt"),
            decode_hex(document["kdf_salt_hex"].as_str().unwrap()),
        )
        .unwrap();
        for entry in document["entries"].as_array().unwrap() {
            std::fs::write(
                credentials.join(format!("{}.enc", entry["key"].as_str().unwrap())),
                entry["ciphertext"].as_str().unwrap(),
            )
            .unwrap();
        }
        (CredentialStore::new(&dir), dir)
    }

    #[test]
    fn decrypts_what_the_python_store_wrote() {
        let document = fixture();
        let entries = document["entries"].as_array().expect("entries");
        assert!(
            entries.len() >= 3,
            "the fixture must carry several credentials, not {}",
            entries.len()
        );
        let (store, dir) = store_from_fixture("decrypt");
        for entry in entries {
            let key = entry["key"].as_str().unwrap();
            let expected = entry["value"].as_str().unwrap();
            assert_eq!(
                store.retrieve(key).as_deref(),
                Some(expected),
                "`{key}` did not decrypt to the value Python stored"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wrong_secret_reads_as_absent_instead_of_panicking() {
        let (store, dir) = store_from_fixture("wrong-secret");
        // Replace the secret with a different 32-byte value.
        std::fs::write(store.dir().join(".fallback_secret"), [7u8; 32]).unwrap();
        let document = fixture();
        let key = document["entries"][0]["key"].as_str().unwrap();
        assert_eq!(store.retrieve(key), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_token_reads_as_absent() {
        let (store, dir) = store_from_fixture("corrupt");
        std::fs::write(store.dir().join("byo_meta_app_id.enc"), "not-a-token").unwrap();
        assert_eq!(store.retrieve("byo_meta_app_id"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_removes_only_the_named_credential() {
        let (store, dir) = store_from_fixture("delete");
        assert!(store.contains("byo_meta_app_id"));
        assert!(store.delete("byo_meta_app_id"));
        assert!(!store.contains("byo_meta_app_id"));
        assert!(
            !store.delete("byo_meta_app_id"),
            "a second delete reports false"
        );
        assert!(
            store.contains("byo_meta_app_secret"),
            "delete must not touch a sibling credential"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unusable_key_is_absent_rather_than_an_error() {
        let (store, dir) = store_from_fixture("unsafe-key");
        assert!(!store.contains("stream_destination:youtube"));
        assert_eq!(store.retrieve("stream_destination:youtube"), None);
        assert!(!store.delete("stream_destination:youtube"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_checked_read_separates_absent_from_unreadable() {
        let (store, dir) = store_from_fixture("checked");
        let document = fixture();
        let key = document["entries"][0]["key"].as_str().unwrap();

        // Present and decryptable.
        assert_eq!(
            store.retrieve_checked(key).expect("readable"),
            document["entries"][0]["value"].as_str().map(str::to_string)
        );
        // Absent: no file, so no error.
        assert_eq!(store.retrieve_checked("never_written"), Ok(None));
        // A key that could never be a file name is absent, not an error.
        assert_eq!(
            store.retrieve_checked("stream_destination:youtube"),
            Ok(None)
        );

        // Present but the key material is gone: an error that names the entry.
        std::fs::remove_file(store.dir().join(SECRET_FILE)).unwrap();
        match store.retrieve_checked(key) {
            Err(ReadError::MissingKeyMaterial { path }) => {
                assert!(path.ends_with(format!("{key}.enc")), "{}", path.display());
            }
            other => panic!("expected MissingKeyMaterial, got {other:?}"),
        }
        // `retrieve` still folds it into `None`, which is Python's contract.
        assert_eq!(store.retrieve(key), None);
        // Reading must not have recreated the material.
        assert!(!store.dir().join(SECRET_FILE).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wrong_secret_is_unreadable_rather_than_absent() {
        let (store, dir) = store_from_fixture("wrong-secret-checked");
        std::fs::write(store.dir().join(SECRET_FILE), [7u8; 32]).unwrap();
        let document = fixture();
        let key = document["entries"][0]["key"].as_str().unwrap();
        match store.retrieve_checked(key) {
            Err(ReadError::Unreadable { detail, .. }) => {
                assert!(detail.contains("HMAC mismatch"), "{detail}");
            }
            other => panic!("expected Unreadable, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The temp name is unique per CALL, not per clock tick.
    ///
    /// This is the property the nanosecond stamp alone could not give: two
    /// threads can read the same value, and a coarse clock can hand two calls
    /// the same tick. The counter makes a same-process collision impossible, so
    /// the `AlreadyExists` retry is a leftover-from-a-crash path rather than the
    /// thing that keeps concurrent writers apart.
    ///
    /// Proven by generating names from many threads at once and asserting the
    /// set has no duplicates — the pre-fix name (pid + nanos, no counter)
    /// collides under exactly this load.
    #[test]
    fn temp_names_are_unique_per_call_not_per_clock_tick() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-temp-names-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let barrier = std::sync::Arc::clone(&barrier);
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                (0..500)
                    .map(|_| temp_path(&dir, ".fallback_secret"))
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent writers of one credential all succeed, the file is one
    /// writer's complete payload, and no temp file survives.
    ///
    /// The pre-fix primitive lost writes here: two calls in one process that
    /// picked the same nanosecond made the loser's `create_new` fail
    /// `AlreadyExists`, and `write_secret` returned that error instead of
    /// retrying — so a credential write could be dropped outright.
    #[test]
    fn concurrent_writers_of_one_credential_all_succeed() {
        const WRITERS: usize = 16;
        const ROUNDS: usize = 200;

        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-concurrent-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join(".fallback_secret");

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(WRITERS));
        let failures = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first_error = std::sync::Arc::new(std::sync::Mutex::new(String::new()));

        let mut handles = Vec::new();
        for writer in 0..WRITERS {
            let barrier = std::sync::Arc::clone(&barrier);
            let failures = std::sync::Arc::clone(&failures);
            let first_error = std::sync::Arc::clone(&first_error);
            let target = target.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for round in 0..ROUNDS {
                    // Unique per writer so a mixed document is detectable, and
                    // long enough to be torn if the rename were not atomic.
                    let payload = format!("writer:{writer}\nround:{round}\n{}", "x".repeat(4096));
                    if let Err(error) = write_secret(&target, payload.as_bytes()) {
                        failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let mut slot = first_error.lock().unwrap();
                        if slot.is_empty() {
                            *slot = error;
                        }
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().expect("writer thread panicked");
        }

        let failed = failures.load(std::sync::atomic::Ordering::Relaxed);
        let message = first_error.lock().unwrap().clone();
        assert_eq!(
            failed,
            0,
            "{failed} of {} concurrent credential writes failed; first error: {message}",
            WRITERS * ROUNDS
        );

        let document = std::fs::read_to_string(&target).expect("the credential exists");
        assert!(
            document.starts_with("writer:") && document.ends_with(&"x".repeat(4096)),
            "the credential is not one writer's complete payload: {:?}",
            &document[..document.len().min(64)]
        );

        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .expect("read the credentials directory")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files were left behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent `CredentialStore::store()` calls for one key all succeed, and
    /// the credential that survives is one writer's complete value.
    ///
    /// This is the public-API form of the defect: `store()` is what every
    /// platform's credential goes through, and the pre-fix `write_secret` lost
    /// the write outright when two calls in one process picked the same
    /// nanosecond for the temp name.
    ///
    /// **What this test does and does not prove.** It pins the caller-visible
    /// contract — no error, a decryptable credential, no temp litter — which is
    /// what a platform integration actually holds. It is NOT the red-proof for
    /// the collision: `store()` derives the key with scrypt on every call
    /// (~130 ms here), so the temp names are generated far enough apart that the
    /// pre-fix name generator almost never collides. Measured: this test passes
    /// against the pre-fix primitive at 16x8, 16x12 with a per-round barrier,
    /// and 64x12. The red-proof lives in the in-module tests, which drive the
    /// primitive directly and DO fail on the pre-fix code
    /// (`temp_names_are_unique_per_call_not_per_clock_tick`,
    /// `an_occupied_temp_name_is_retried_not_fatal`,
    /// `concurrent_writers_of_one_credential_all_succeed`).
    ///
    /// The key material is created up front, single-threaded, so the test
    /// exercises the credential write rather than the separate first-use
    /// materialization race (two threads both generating a secret and salt).
    #[test]
    fn concurrent_store_calls_for_one_key_all_succeed() {
        // `store()` runs scrypt per call, so the round count is kept small: 16
        // threads x 4 rounds is 64 overlapping writes, enough to exercise the
        // concurrent path without a multi-minute test.
        const WRITERS: usize = 16;
        const ROUNDS: usize = 4;

        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-store-concurrent-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = CredentialStore::new(&dir);
        store
            .ensure_material()
            .expect("the key material is created before the writers start");

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(WRITERS));
        let failures = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first_error = std::sync::Arc::new(std::sync::Mutex::new(String::new()));

        let mut handles = Vec::new();
        for writer in 0..WRITERS {
            let barrier = std::sync::Arc::clone(&barrier);
            let failures = std::sync::Arc::clone(&failures);
            let first_error = std::sync::Arc::clone(&first_error);
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for round in 0..ROUNDS {
                    // Synthetic, unique per writer, and long enough that a torn
                    // write would not decrypt.
                    let value = format!(
                        "synthetic-writer-{writer}-round-{round}-{}",
                        "y".repeat(2048)
                    );
                    if let Err(error) = store.store("byo_meta_app_secret", &value) {
                        failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let mut slot = first_error.lock().unwrap();
                        if slot.is_empty() {
                            *slot = error;
                        }
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().expect("store() thread panicked");
        }

        let failed = failures.load(std::sync::atomic::Ordering::Relaxed);
        let message = first_error.lock().unwrap().clone();
        assert_eq!(
            failed,
            0,
            "{failed} of {} concurrent store() calls failed; first error: {message}",
            WRITERS * ROUNDS
        );

        // The surviving credential must decrypt, and must be one writer's whole
        // value rather than a mixture or a truncation.
        let stored = store
            .retrieve("byo_meta_app_secret")
            .expect("the credential is readable after concurrent writes");
        assert!(
            stored.starts_with("synthetic-writer-") && stored.ends_with(&"y".repeat(2048)),
            "the credential is not one writer's complete value: {:?}",
            &stored[..stored.len().min(64)]
        );

        let leftovers: Vec<String> = std::fs::read_dir(store.dir())
            .expect("read the credentials directory")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files were left behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A write leaves no temp file behind, and the file it wrote is `0600`.
    #[test]
    fn a_secret_write_leaves_no_temp_file_and_is_owner_only() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-mode-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join(".fallback_secret");

        write_secret(&target, b"synthetic-secret-material").unwrap();
        write_secret(&target, b"synthetic-secret-material").unwrap();

        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"synthetic-secret-material".to_vec()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "the credential must be owner-only, got {mode:o}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A temp name that already exists is retried, not reported as a failure.
    ///
    /// This is the `AlreadyExists` branch, driven deterministically: the name
    /// generator hands back an occupied name on its first call and a free one
    /// afterwards. The pre-fix primitive had no retry at all, so a collision —
    /// which the pre-fix name generator produced 1966 times in 6400 calls under
    /// 16 threads — failed the credential write outright.
    #[test]
    fn an_occupied_temp_name_is_retried_not_fatal() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-retry-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join(".fallback_secret");
        // A crashed writer's leftover, named exactly as `temp_path` names one
        // (`.{name}.tmp.…`, where `name` is the target's file name).
        let occupied = |dir: &Path, name: &str| dir.join(format!(".{name}.tmp.occupied"));
        let leftover = occupied(&dir, ".fallback_secret");
        std::fs::write(&leftover, b"stale").unwrap();

        let mut calls = 0;
        write_secret_with_names(&target, b"fresh", |dir, name| {
            calls += 1;
            if calls == 1 {
                occupied(dir, name)
            } else {
                dir.join(format!(".{name}.tmp.free.{calls}"))
            }
        })
        .expect("an occupied temp name must be retried, not fatal");

        assert_eq!(
            calls, 2,
            "the first name was occupied, so a second was tried"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"fresh".to_vec());
        assert!(
            leftover.exists(),
            "the leftover is not this call's to remove, so it must survive"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A leftover temp file from a crashed writer does not break the next write.
    #[test]
    fn a_leftover_temp_file_does_not_break_the_next_write() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-leftover-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join(".fallback_secret");
        let leftover = dir.join(format!(".fallback_secret.tmp.{}.0.0", std::process::id()));
        std::fs::write(&leftover, b"stale").unwrap();

        write_secret(&target, b"fresh").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"fresh".to_vec());
        assert!(
            leftover.exists(),
            "the leftover is not this call's to remove, so it must survive"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failure AFTER the temp file exists removes that temp file, and only
    /// that one.
    ///
    /// The cleanup path must name the file this call created. A version that
    /// regenerated a name instead would leave the real temp file behind — a
    /// `0600` file holding secret material, which is the leak half of the
    /// defect. Forced deterministically: the rename target is a directory, so
    /// `rename` fails after the write has already landed in the temp file.
    #[test]
    fn a_failure_after_the_temp_file_exists_removes_that_temp_file() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-cleanup-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // The rename target is a DIRECTORY, so `rename(tmp, path)` fails.
        let target = dir.join(".fallback_secret");
        std::fs::create_dir_all(&target).unwrap();

        let error = write_secret(&target, b"synthetic-secret-material")
            .expect_err("renaming onto a directory must fail");
        assert!(!error.is_empty());

        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a failed write left secret material behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed write leaves the previous credential intact rather than
    /// truncating it to zero bytes.
    #[test]
    fn a_failed_write_keeps_the_previous_credential() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-intact-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join(".fallback_secret");
        write_secret(&target, b"original").unwrap();

        // A path whose parent is a FILE cannot be created, so the write fails
        // before the rename and the original must be untouched.
        let blocked = dir.join("not-a-dir");
        std::fs::write(&blocked, b"x").unwrap();
        let doomed = blocked.join("nested").join(".fallback_secret");
        assert!(write_secret(&doomed, b"replacement").is_err());

        assert_eq!(std::fs::read(&target).unwrap(), b"original".to_vec());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent first-use of one store publishes exactly ONE key material.
    ///
    /// This is the contract the exclusive publish exists for: two processes
    /// (the dashboard and `xpst ui`, or two `serve` runs) that start at once
    /// must derive the same Fernet key, or every credential one writes is
    /// unreadable to the other. `load_or_create` returns the material it
    /// published, so every caller must come back with the bytes the file holds.
    ///
    /// The publish writes its temp file under a name of its own, so it must use
    /// the same per-call unique generator as `write_secret` — a pid+nanos name
    /// collides between threads of one process, the loser's `create_new` fails
    /// `AlreadyExists`, and the fallback then renames over the winner.
    #[test]
    fn concurrent_first_use_publishes_one_key_material() {
        const CALLERS: usize = 16;
        const ROUNDS: usize = 40;

        for round in 0..ROUNDS {
            let dir = std::env::temp_dir().join(format!(
                "xpst-credentials-exclusive-{}-{}-{round}",
                std::process::id(),
                unique_suffix()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let store = std::sync::Arc::new(CredentialStore::new(&dir));

            let barrier = std::sync::Arc::new(std::sync::Barrier::new(CALLERS));
            let mut handles = Vec::new();
            for _ in 0..CALLERS {
                let barrier = std::sync::Arc::clone(&barrier);
                let store = std::sync::Arc::clone(&store);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    store
                        .load_or_create(SECRET_FILE, SECRET_BYTES)
                        .expect("first-use material must be published, not lost")
                }));
            }

            let mut published = Vec::new();
            for handle in handles {
                published.push(handle.join().expect("material thread panicked"));
            }

            let on_disk = std::fs::read(store.dir().join(SECRET_FILE)).unwrap();
            for (index, material) in published.iter().enumerate() {
                assert_eq!(
                    material, &on_disk,
                    "caller {index} kept material the file no longer holds: \
                     concurrent first use published more than one key"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// An occupied temp name is retried, not fatal, and the retry publishes.
    ///
    /// Driven deterministically: the name generator hands back an occupied name
    /// first and a free one afterwards. Without the retry the write fails
    /// outright, which is exactly what a same-process collision used to do.
    #[test]
    fn an_occupied_publish_temp_name_is_retried_not_fatal() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-publish-retry-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join(SECRET_FILE);
        // Named exactly as the generator below names it, so the first attempt
        // really does hit an existing file.
        let occupied = |dir: &Path, name: &str| dir.join(format!(".{name}.tmp.occupied"));
        let leftover = occupied(&dir, SECRET_FILE);
        std::fs::write(&leftover, b"stale").unwrap();

        let mut calls = 0;
        let created = publish_exclusive_with_names(&target, b"fresh", |dir, name| {
            calls += 1;
            if calls == 1 {
                occupied(dir, name)
            } else {
                dir.join(format!(".{name}.tmp.free.{calls}"))
            }
        })
        .expect("an occupied temp name must be retried, not fatal");

        assert_eq!(
            created,
            PublishOutcome::Created,
            "this call published the file"
        );
        assert_eq!(
            calls, 2,
            "the first name was occupied, so a second was tried"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"fresh".to_vec());
        assert!(
            leftover.exists(),
            "the leftover is not this call's to remove, so it must survive"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A peer that published first wins: this call yields and never overwrites.
    ///
    /// This is the whole point of the exclusive publish. The loser must report
    /// `Ok(false)` and leave the winner's bytes untouched, so both processes
    /// derive the same key material.
    #[test]
    fn a_peer_that_published_first_is_never_overwritten() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-publish-yield-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join(SECRET_FILE);
        std::fs::write(&target, b"winner").unwrap();

        let created =
            publish_exclusive(&target, b"loser").expect("losing the link race is not an error");

        assert_eq!(
            created,
            PublishOutcome::AlreadyExists,
            "the peer got there first, so this call did not create it"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"winner".to_vec(),
            "the winner's bytes must survive the loser's attempt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_material_is_reported_only_when_both_halves_exist() {
        let (store, dir) = store_from_fixture("material");
        assert!(store.key_material().is_some());
        std::fs::remove_file(store.dir().join(SALT_FILE)).unwrap();
        assert!(
            store.key_material().is_none(),
            "half the material is not material"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent first-use `CredentialStore::store()` calls across distinct
    /// keys on a brand-new directory must all succeed and every credential must
    /// decrypt back under the single published secret and salt.
    ///
    /// Unlike `concurrent_store_calls_for_one_key_all_succeed` (which calls
    /// `ensure_material()` single-threaded first), this exercises the real
    /// cold-start race where every thread hits `load_or_create` for both
    /// `.fallback_secret` and `.fallback_salt` simultaneously.
    #[test]
    fn concurrent_first_use_store_across_keys_loses_no_credentials() {
        const WRITERS: usize = 16;

        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-cold-start-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = std::sync::Arc::new(CredentialStore::new(&dir));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(WRITERS));

        let mut handles = Vec::new();
        for writer in 0..WRITERS {
            let barrier = std::sync::Arc::clone(&barrier);
            let store = std::sync::Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                let key = format!("synthetic_cred_{writer}");
                let value = format!("synthetic-value-{writer}-{}", "z".repeat(512));
                barrier.wait();
                store
                    .store(&key, &value)
                    .expect("concurrent cold-start store must succeed");
                (key, value)
            }));
        }

        let mut expected = Vec::new();
        for handle in handles {
            expected.push(handle.join().expect("cold-start writer thread panicked"));
        }

        assert_eq!(
            std::fs::read(store.dir().join(SECRET_FILE)).unwrap().len(),
            SECRET_BYTES
        );
        assert_eq!(
            std::fs::read(store.dir().join(SALT_FILE)).unwrap().len(),
            SALT_BYTES
        );
        for (key, value) in &expected {
            assert_eq!(
                store
                    .retrieve_checked(key)
                    .expect("credential written during cold-start race must decrypt"),
                Some(value.clone()),
                "credential `{key}` was lost or bricked during concurrent first-use"
            );
        }

        let leftovers: Vec<String> = std::fs::read_dir(store.dir())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files were left behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A create landing between the initial `NotFound` load miss and the
    /// publish attempt must NEVER be clobbered — on either the primary
    /// `hard_link` path or the `HardLinkUnsupported` fallback path.
    ///
    /// Before this fix, the `Err(_)` fallback called `write_secret` (a plain
    /// `rename`), which unconditionally overwrote the peer's secret and
    /// permanently bricked every credential encrypted under it.
    #[test]
    fn a_create_landing_between_load_miss_and_write_never_clobbers() {
        for simulate_no_hardlinks in [false, true] {
            let dir = std::env::temp_dir().join(format!(
                "xpst-credentials-interleaved-{simulate_no_hardlinks}-{}-{}",
                std::process::id(),
                unique_suffix()
            ));
            let store = CredentialStore::new(&dir);
            std::fs::create_dir_all(store.dir()).unwrap();
            let secret_path = store.dir().join(SECRET_FILE);
            let winner = vec![0x42u8; SECRET_BYTES];

            let published = store
                .load_or_create_with(
                    SECRET_FILE,
                    SECRET_BYTES,
                    |path, data| {
                        if simulate_no_hardlinks {
                            Err(PublishError::HardLinkUnsupported)
                        } else {
                            publish_exclusive(path, data)
                        }
                    },
                    &MaterialReadRetry::production(),
                    || {
                        // Peer creates the file after our load miss and before
                        // our publish attempt runs.
                        write_secret(&secret_path, &winner).unwrap();
                    },
                )
                .expect("yielding to an interleaved creator must succeed");

            assert_eq!(
                published, winner,
                "caller must return the winner's material (no_hardlinks={simulate_no_hardlinks})"
            );
            assert_eq!(
                std::fs::read(&secret_path).unwrap(),
                winner,
                "the winner's file on disk must not be clobbered \
                 (no_hardlinks={simulate_no_hardlinks})"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Concurrent first-use when the filesystem does not support hard links
    /// still publishes exactly ONE key material and never clobbers the winner.
    #[test]
    fn concurrent_first_use_without_hard_links_publishes_one_key_material() {
        const CALLERS: usize = 16;
        const ROUNDS: usize = 20;

        for round in 0..ROUNDS {
            let dir = std::env::temp_dir().join(format!(
                "xpst-credentials-no-hardlinks-{}-{}-{round}",
                std::process::id(),
                unique_suffix()
            ));
            let store = std::sync::Arc::new(CredentialStore::new(&dir));
            std::fs::create_dir_all(store.dir()).unwrap();

            let barrier = std::sync::Arc::new(std::sync::Barrier::new(CALLERS));
            let mut handles = Vec::new();
            for _ in 0..CALLERS {
                let barrier = std::sync::Arc::clone(&barrier);
                let store = std::sync::Arc::clone(&store);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    store
                        .load_or_create_with(
                            SECRET_FILE,
                            SECRET_BYTES,
                            |_, _| Err(PublishError::HardLinkUnsupported),
                            &MaterialReadRetry::production(),
                            || {},
                        )
                        .expect("create_new fallback must succeed under concurrency")
                }));
            }

            let mut published = Vec::new();
            for handle in handles {
                published.push(handle.join().expect("fallback thread panicked"));
            }

            let on_disk = std::fs::read(store.dir().join(SECRET_FILE)).unwrap();
            assert_eq!(on_disk.len(), SECRET_BYTES);
            for (index, material) in published.iter().enumerate() {
                assert_eq!(
                    material, &on_disk,
                    "caller {index} diverged under create_new fallback"
                );
            }

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(store.dir().join(SECRET_FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "fallback file must be 0600, got {mode:o}");
            }

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A non-`NotFound` read error (such as `IsADirectory` or `PermissionDenied`)
    /// must fail loudly instead of treating the file as absent and clobbering it.
    #[test]
    fn a_non_not_found_read_error_never_clobbers_existing_material() {
        // Cross-platform non-NotFound error: target path is a directory.
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-isdir-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let store = CredentialStore::new(&dir);
        let secret_dir = store.dir().join(SECRET_FILE);
        std::fs::create_dir_all(&secret_dir).unwrap();

        let error = store
            .load_or_create(SECRET_FILE, SECRET_BYTES)
            .expect_err("reading a directory as secret material must fail");
        assert!(error.contains("could not read"), "{error}");
        assert!(
            secret_dir.is_dir(),
            "existing directory entry must not be clobbered"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Unix permission-denied check: an unreadable existing secret file must
        // never be overwritten.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let (store, dir) = store_from_fixture("perm-denied");
            let secret_path = store.dir().join(SECRET_FILE);
            let original = std::fs::read(&secret_path).unwrap();
            std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o000)).unwrap();

            // Skip only if the test runner has CAP_DAC_OVERRIDE (e.g. root) and
            // can still read a 0000 file.
            if std::fs::read(&secret_path).is_err() {
                let error = store
                    .load_or_create(SECRET_FILE, SECRET_BYTES)
                    .expect_err("EACCES on existing secret must fail, not overwrite");
                assert!(error.contains("could not read"), "{error}");
            }

            std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                std::fs::read(&secret_path).unwrap(),
                original,
                "existing secret material must survive a read permission failure"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A non-`HardLinkUnsupported` error from `publish_exclusive` must be
    /// returned as an error and must NOT fall back to a clobbering rename.
    #[test]
    fn a_real_publish_io_error_does_not_fall_back_to_clobbering_rename() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-io-err-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let store = CredentialStore::new(&dir);
        std::fs::create_dir_all(store.dir()).unwrap();
        let secret_path = store.dir().join(SECRET_FILE);
        let winner = vec![0x99u8; SECRET_BYTES];

        let error = store
            .load_or_create_with(
                SECRET_FILE,
                SECRET_BYTES,
                |_, _| Err(PublishError::Io("simulated ENOSPC".to_string())),
                &MaterialReadRetry {
                    delays: &[],
                    wait: &|_| {},
                },
                || {
                    write_secret(&secret_path, &winner).unwrap();
                },
            )
            .expect_err("a real publish I/O error must propagate");
        assert!(error.contains("simulated ENOSPC"), "{error}");
        assert_eq!(
            std::fs::read(&secret_path).unwrap(),
            winner,
            "an I/O error must never fall back to overwriting the peer's file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A permanently torn, empty, or oversized key-material file must be
    /// rejected — never silently accepted to derive a weak/corrupt key, and
    /// never silently overwritten.
    #[test]
    fn a_torn_or_partial_file_is_rejected_without_bricking_or_clobbering() {
        for (label, bad_bytes) in [
            ("empty", Vec::new()),
            ("partial", vec![0x5Au8; 7]),
            ("oversized", vec![0x5Au8; SECRET_BYTES + 8]),
        ] {
            let (store, dir) = store_from_fixture(&format!("torn-{label}"));
            let secret_path = store.dir().join(SECRET_FILE);
            std::fs::write(&secret_path, &bad_bytes).unwrap();

            // `load_or_create` must refuse the torn bytes and leave disk untouched.
            let error = store
                .load_or_create_with(
                    SECRET_FILE,
                    SECRET_BYTES,
                    publish_exclusive,
                    &MaterialReadRetry {
                        delays: &[Duration::from_millis(1)],
                        wait: &|_| {},
                    },
                    || {},
                )
                .expect_err("torn/corrupt key material must be rejected");
            assert!(
                error.contains(&format!(
                    "expected {SECRET_BYTES} bytes, found {}",
                    bad_bytes.len()
                )),
                "{label}: unexpected error: {error}"
            );
            assert_eq!(
                std::fs::read(&secret_path).unwrap(),
                bad_bytes,
                "{label}: torn file must not be silently overwritten"
            );

            // `store()` and `ensure_material()` must refuse rather than seal a
            // credential under torn material.
            assert!(store.store("new_cred", "synthetic-value").is_err());
            assert!(!store.contains("new_cred"));
            assert!(store.ensure_material().is_err());

            // `retrieve_checked()` reports `Unreadable` naming the truncation,
            // while `retrieve()` keeps Python's `None` contract.
            let document = fixture();
            let existing_key = document["entries"][0]["key"].as_str().unwrap();
            match store.retrieve_checked(existing_key) {
                Err(ReadError::Unreadable { detail, .. }) => {
                    assert!(
                        detail.contains(&format!(
                            "expected {SECRET_BYTES} bytes, found {}",
                            bad_bytes.len()
                        )),
                        "{label}: {detail}"
                    );
                }
                other => panic!("{label}: expected Unreadable, got {other:?}"),
            }
            assert_eq!(store.retrieve(existing_key), None);

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A transient torn/partial read (where a concurrent non-atomic writer
    /// finishes writing all expected bytes shortly after creating the file)
    /// succeeds once the full material lands, both on initial read and after
    /// yielding to `AlreadyExists`.
    ///
    /// The peer writer is driven by a channel handshake, not a `sleep`: the
    /// reader's retry wait asks the peer to finish and blocks until it has.
    /// A `sleep(10ms)` writer thread could be starved past the whole retry
    /// budget under a loaded test binary, which made this test a ~30% flake
    /// on main CI while the production retry schedule was fine.
    #[test]
    fn a_transient_torn_file_that_completes_is_read_cleanly() {
        // Case 1: initial read sees partial bytes while a peer finishes writing.
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-transient-torn-init-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let store = CredentialStore::new(&dir);
        std::fs::create_dir_all(store.dir()).unwrap();
        let secret_path = store.dir().join(SECRET_FILE);
        std::fs::write(&secret_path, [0xABu8; 10]).unwrap();

        let complete = vec![0xCDu8; SECRET_BYTES];
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let writer_path = secret_path.clone();
        let writer_bytes = complete.clone();
        let writer = std::thread::spawn(move || {
            go_rx
                .recv()
                .expect("the reader must ask the peer to finish the write");
            write_secret(&writer_path, &writer_bytes).unwrap();
            done_tx.send(()).unwrap();
        });

        let signalled = std::cell::Cell::new(false);
        let wait = |_delay: Duration| {
            if !signalled.replace(true) {
                go_tx.send(()).unwrap();
                done_rx.recv().expect("the peer writer must finish");
            }
        };
        let retry = MaterialReadRetry {
            delays: MATERIAL_READ_RETRY_DELAYS,
            wait: &wait,
        };
        let loaded = store
            .load_or_create_with(SECRET_FILE, SECRET_BYTES, publish_exclusive, &retry, || {})
            .expect("transient partial file that completes must succeed");
        writer.join().expect("writer thread panicked");
        assert!(
            signalled.get(),
            "the reader must have observed the torn file and retried"
        );
        assert_eq!(loaded, complete);
        let _ = std::fs::remove_dir_all(&dir);

        // Case 2: loser gets `AlreadyExists` while the winner is still writing
        // bytes (as on the `create_new` fallback when hard links are absent).
        let dir = std::env::temp_dir().join(format!(
            "xpst-credentials-transient-torn-yield-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let store = CredentialStore::new(&dir);
        std::fs::create_dir_all(store.dir()).unwrap();
        let secret_path = store.dir().join(SECRET_FILE);
        let complete = vec![0xEFu8; SECRET_BYTES];
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let writer_slot = std::sync::Mutex::new(None::<std::thread::JoinHandle<()>>);
        let signalled = std::cell::Cell::new(false);
        let wait = |_delay: Duration| {
            if !signalled.replace(true) {
                go_tx.send(()).unwrap();
                done_rx.recv().expect("the peer writer must finish");
            }
        };
        let retry = MaterialReadRetry {
            delays: MATERIAL_READ_RETRY_DELAYS,
            wait: &wait,
        };
        let go_rx = std::sync::Mutex::new(Some(go_rx));
        let done_tx = std::sync::Mutex::new(Some(done_tx));

        let loaded = store
            .load_or_create_with(
                SECRET_FILE,
                SECRET_BYTES,
                |_, _| Ok(PublishOutcome::AlreadyExists),
                &retry,
                || {
                    // Simulate a peer that just created the file (0 bytes) and
                    // finishes writing once the reader's retry asks it to.
                    std::fs::write(&secret_path, []).unwrap();
                    let path = secret_path.clone();
                    let bytes = complete.clone();
                    let go_rx = go_rx.lock().unwrap().take().expect("one peer writer");
                    let done_tx = done_tx.lock().unwrap().take().expect("one peer writer");
                    *writer_slot.lock().unwrap() = Some(std::thread::spawn(move || {
                        go_rx
                            .recv()
                            .expect("the reader must ask the peer to finish the write");
                        write_secret(&path, &bytes).unwrap();
                        done_tx.send(()).unwrap();
                    }));
                },
            )
            .expect("loser yielding to an in-flight writer must read complete material");
        if let Some(handle) = writer_slot.lock().unwrap().take() {
            handle.join().expect("peer writer thread panicked");
        }
        assert!(
            signalled.get(),
            "the loser must have observed the torn file and retried"
        );
        assert_eq!(loaded, complete);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
