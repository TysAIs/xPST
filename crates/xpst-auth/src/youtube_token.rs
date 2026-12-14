//! The plaintext `youtube_token.json` → `youtube_token.enc` read-forward
//! migration (plan §4.2).
//!
//! The shipped Python engine writes the YouTube token twice: the
//! library-native plaintext file `credentials/youtube_token.json` (which
//! `google-auth` reads) and the encrypted store entry `youtube_token`. The
//! plaintext copy is the one that leaks — into backups, sync tools, a
//! world-readable umask — so the rebuild reads the encrypted entry first and
//! seals the plaintext into it when the entry is absent.
//!
//! Three rules make this a migration rather than a copy:
//!
//! 1. **The encrypted entry wins.** If `youtube_token.enc` exists and decrypts,
//!    the plaintext file is not even opened. A stale plaintext file must never
//!    overwrite a fresher encrypted one.
//! 2. **The seal is verified before it is trusted.** The value is written, read
//!    back through the store, and compared with the plaintext. A store that
//!    cannot round-trip its own write is a broken store, and reporting the
//!    migration as done would leave the operator with a credential nothing can
//!    read.
//! 3. **The plaintext is never written again.** The migration only reads it.
//!    `xpst auth cleanup-plaintext` is the separate, explicit removal step.
//!
//! The file is written `0600` by [`CredentialStore::store`] (atomic temp file in
//! the same directory, `fsync`, rename), which is what the test asserts.

use std::path::{Path, PathBuf};

use crate::credentials::CredentialStore;

/// The encrypted store key the YouTube token lives under.
pub const YOUTUBE_TOKEN_KEY: &str = "youtube_token";
/// The library-native plaintext file, relative to `credentials/`.
pub const YOUTUBE_TOKEN_FILE: &str = "youtube_token.json";

/// What the read-forward migration did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Migration {
    /// The encrypted entry already existed and decrypted; nothing was written.
    AlreadyEncrypted,
    /// The plaintext file was sealed into the encrypted entry and verified.
    Sealed {
        /// The plaintext file that was read (never modified).
        source: PathBuf,
        /// The encrypted entry that was written.
        target: PathBuf,
    },
    /// Neither the entry nor the plaintext file exists.
    Absent,
    /// The plaintext file exists but is not a JSON object, so it was left alone.
    ///
    /// A corrupt token file is not something to seal: the operator has to
    /// re-authenticate, and a sealed copy of garbage would make the status
    /// surface report a credential that cannot work.
    Unreadable {
        /// The plaintext file that could not be parsed.
        source: PathBuf,
        /// Why it could not be parsed.
        detail: String,
    },
}

impl Migration {
    /// True when this run wrote the encrypted entry.
    #[must_use]
    pub fn wrote(&self) -> bool {
        matches!(self, Self::Sealed { .. })
    }
}

/// Read the YouTube token, sealing a plaintext file into the encrypted store on
/// the way (plan §4.2).
///
/// Returns the token document as the store holds it. `Ok(None)` means neither
/// form exists — the honest answer for a profile that never connected YouTube.
///
/// The store is only written when the plaintext file exists AND the encrypted
/// entry does not, so a read-only status command on an already-migrated profile
/// creates nothing.
pub fn read_youtube_token(config_dir: &Path) -> Result<(Option<String>, Migration), String> {
    let store = CredentialStore::new(config_dir);
    let plaintext = config_dir.join("credentials").join(YOUTUBE_TOKEN_FILE);

    // 1. The encrypted entry wins, and a present-but-unreadable entry is NOT
    //    replaced by the plaintext: the operator's fresher credential may be the
    //    one that fails to decrypt, and overwriting it would destroy it.
    if store.contains(YOUTUBE_TOKEN_KEY) {
        return match store.retrieve_checked(YOUTUBE_TOKEN_KEY) {
            Ok(Some(value)) => Ok((Some(value), Migration::AlreadyEncrypted)),
            Ok(None) => Ok((None, Migration::Absent)),
            Err(error) => Err(error.to_string()),
        };
    }

    // 2. No entry: seal the plaintext, if there is one.
    if !plaintext.exists() {
        return Ok((None, Migration::Absent));
    }
    let text = std::fs::read_to_string(&plaintext)
        .map_err(|error| format!("{} could not be read: {error}", plaintext.display()))?;
    if serde_json::from_str::<serde_json::Value>(&text)
        .map(|value| !value.is_object())
        .unwrap_or(true)
    {
        return Ok((
            None,
            Migration::Unreadable {
                source: plaintext,
                detail: "not a JSON object".to_string(),
            },
        ));
    }

    store
        .store(YOUTUBE_TOKEN_KEY, &text)
        .map_err(|error| format!("could not seal {}: {error}", plaintext.display()))?;

    // 3. Verify the seal before reporting it. A store that cannot read back its
    //    own write must not be reported as migrated.
    let sealed = store
        .retrieve_checked(YOUTUBE_TOKEN_KEY)
        .map_err(|error| format!("the sealed entry could not be read back: {error}"))?
        .ok_or_else(|| "the sealed entry vanished between write and read".to_string())?;
    if sealed != text {
        return Err(format!(
            "the sealed entry does not round-trip: wrote {} bytes, read back {}",
            text.len(),
            sealed.len()
        ));
    }

    Ok((
        Some(sealed),
        Migration::Sealed {
            source: plaintext,
            target: store.dir().join(format!("{YOUTUBE_TOKEN_KEY}.enc")),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway profile directory.
    fn profile(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xpst-youtube-migration-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(dir.join("credentials")).unwrap();
        dir
    }

    /// A token document shaped like `google-auth`'s `Credentials.to_json()`.
    /// Synthetic values only.
    fn token_document() -> String {
        serde_json::json!({
            "token": "fic-access-token-0000000000",
            "refresh_token": "fic-refresh-token-0000000000",
            "token_uri": "https://oauth2.googleapis.com/token",
            "client_id": "fic-client-id.apps.googleusercontent.com",
            "client_secret": "fic-client-secret",
            "scopes": ["https://www.googleapis.com/auth/youtube.upload"],
            "expiry": "2026-01-01T00:00:00Z",
        })
        .to_string()
    }

    #[test]
    fn a_plaintext_token_is_sealed_into_the_encrypted_store() {
        let dir = profile("seal");
        let plaintext = dir.join("credentials").join(YOUTUBE_TOKEN_FILE);
        std::fs::write(&plaintext, token_document()).unwrap();

        let (value, migration) = read_youtube_token(&dir).expect("migration");
        assert!(migration.wrote(), "{migration:?}");
        assert_eq!(value.as_deref(), Some(token_document().as_str()));

        // The encrypted entry exists and decrypts to the same document.
        let store = CredentialStore::new(&dir);
        assert!(store.contains(YOUTUBE_TOKEN_KEY));
        assert_eq!(
            store.retrieve(YOUTUBE_TOKEN_KEY).as_deref(),
            Some(token_document().as_str())
        );

        // The plaintext file is still there — the migration only reads it.
        assert!(
            plaintext.exists(),
            "the migration must not delete the source"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sealed_entry_is_owner_only() {
        let dir = profile("mode");
        std::fs::write(
            dir.join("credentials").join(YOUTUBE_TOKEN_FILE),
            token_document(),
        )
        .unwrap();
        let (_, migration) = read_youtube_token(&dir).expect("migration");
        let Migration::Sealed { target, .. } = migration else {
            panic!("expected a seal, got {migration:?}");
        };

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "{} is {mode:o}, not 0600",
                target.display()
            );
        }
        // The credentials directory itself is owner-only too.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("credentials"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "credentials/ is {mode:o}, not 0700");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_existing_encrypted_entry_wins_over_a_stale_plaintext_file() {
        let dir = profile("wins");
        let store = CredentialStore::new(&dir);
        let fresh = serde_json::json!({"token": "fic-fresh", "refresh_token": "fic-r"});
        store.store_json(YOUTUBE_TOKEN_KEY, &fresh).unwrap();
        // A stale plaintext file with a different token.
        std::fs::write(
            dir.join("credentials").join(YOUTUBE_TOKEN_FILE),
            serde_json::json!({"token": "fic-stale"}).to_string(),
        )
        .unwrap();

        let (value, migration) = read_youtube_token(&dir).expect("read");
        assert_eq!(migration, Migration::AlreadyEncrypted);
        let parsed: serde_json::Value = serde_json::from_str(&value.unwrap()).unwrap();
        assert_eq!(parsed["token"], serde_json::json!("fic-fresh"));
        // The stale plaintext was not sealed over the fresh entry.
        let stored: serde_json::Value = store.retrieve_json(YOUTUBE_TOKEN_KEY).unwrap();
        assert_eq!(stored["token"], serde_json::json!("fic-fresh"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_read_does_not_rewrite_the_entry() {
        let dir = profile("idempotent");
        std::fs::write(
            dir.join("credentials").join(YOUTUBE_TOKEN_FILE),
            token_document(),
        )
        .unwrap();
        let (_, first) = read_youtube_token(&dir).expect("first");
        assert!(first.wrote());
        let entry = dir.join("credentials").join("youtube_token.enc");
        let before = std::fs::read(&entry).unwrap();

        let (value, second) = read_youtube_token(&dir).expect("second");
        assert_eq!(second, Migration::AlreadyEncrypted);
        assert_eq!(value.as_deref(), Some(token_document().as_str()));
        assert_eq!(
            std::fs::read(&entry).unwrap(),
            before,
            "a second read must not re-seal (a new IV would change the bytes)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_plaintext_file_is_reported_and_not_sealed() {
        let dir = profile("corrupt");
        std::fs::write(
            dir.join("credentials").join(YOUTUBE_TOKEN_FILE),
            "not json at all",
        )
        .unwrap();

        let (value, migration) = read_youtube_token(&dir).expect("read");
        assert!(value.is_none());
        assert!(
            matches!(migration, Migration::Unreadable { .. }),
            "{migration:?}"
        );
        assert!(
            !CredentialStore::new(&dir).contains(YOUTUBE_TOKEN_KEY),
            "garbage must not be sealed into the store"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_profile_with_neither_form_reports_absent_and_creates_nothing() {
        let dir = profile("absent");
        let (value, migration) = read_youtube_token(&dir).expect("read");
        assert!(value.is_none());
        assert_eq!(migration, Migration::Absent);
        // A read must not leave key material behind.
        assert!(!dir
            .join("credentials")
            .join(crate::credentials::SECRET_FILE)
            .exists());
        assert!(!dir
            .join("credentials")
            .join(crate::credentials::SALT_FILE)
            .exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
