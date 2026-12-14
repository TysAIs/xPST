//! The credential-store round trip, pinned in both directions.
//!
//! `crates/xpst-auth` is the profile-path credential store: the shipped Python
//! engine writes `<config dir>/credentials/<key>.enc` as Fernet tokens, and the
//! Rust engine has to read them — and write tokens the Python engine reads
//! back. Both directions are load-bearing, and neither is provable by
//! inspection, so this test replays a fixture captured by
//! `xtask/scripts/capture_credential_round_trip.py` (removed with the parity
//! harness in M0.2; the fixture is frozen with the Python tree), which drove the
//! REAL `xpst.utils.credentials.CredentialStore`:
//!
//! 1. [`python_written_entries_decrypt_in_rust`] — the Python store wrote the
//!    entries; the Rust store must decrypt them to the recorded values.
//! 2. [`rust_written_bytes_are_what_python_read_back`] — the Rust writer's
//!    exact bytes (fixed IV and timestamp) must reproduce the recorded token,
//!    and the fixture records that the shipped Python store read that token
//!    back to the same value.
//!
//! The fixture is data, so no Python is needed at run time. Every value in it
//! is synthetic.
//!
//! **This test is the guard against the second store.** Before tranche 1 the
//! profile path was read through the Argon2id file store `xpst-authflow` shipped, which
//! writes the same directory in a different envelope and cannot decrypt a
//! Python-written entry at all. Pointing this test at that store fails with
//! `could not access …/credentials/.fallback_secret: stream did not contain
//! valid UTF-8` — see the PR body for the recorded tamper proof.

use std::path::{Path, PathBuf};

use serde_json::Value;
use xpst_auth::credentials::{CredentialStore, ReadError, SALT_FILE, SECRET_FILE};
use xpst_auth::seal_deterministic;

/// The fixture, captured from the shipped Python store.
const FIXTURE: &str = include_str!("fixtures/credential_round_trip.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the round-trip fixture is JSON")
}

/// The fixture stores the KDF material as hex: a base64 blob under a key called
/// `secret` is indistinguishable from a leaked credential to a secret scanner,
/// and the values are synthetic.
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

/// A throwaway profile holding the fixture's key material and entries.
///
/// `entries` is `(key, ciphertext)`; the caller decides which direction's
/// tokens go in.
fn profile(
    name: &str,
    document: &Value,
    entries: &[(String, String)],
) -> (CredentialStore, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "xpst-round-trip-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ));
    let credentials = dir.join("credentials");
    std::fs::create_dir_all(&credentials).expect("create credentials dir");
    std::fs::write(
        credentials.join(SECRET_FILE),
        decode_hex(
            document["kdf_material_hex"]
                .as_str()
                .expect("kdf_material_hex"),
        ),
    )
    .expect("write secret");
    std::fs::write(
        credentials.join(SALT_FILE),
        decode_hex(document["kdf_salt_hex"].as_str().expect("kdf_salt_hex")),
    )
    .expect("write salt");
    for (key, ciphertext) in entries {
        std::fs::write(credentials.join(format!("{key}.enc")), ciphertext).expect("write entry");
    }
    (CredentialStore::new(&dir), dir)
}

/// The fixture must carry both directions, or the test below is vacuous.
#[test]
fn the_fixture_carries_both_directions() {
    let document = fixture();
    assert_eq!(document["schema_version"], 1);
    let entries = document["python_written"]
        .as_array()
        .expect("python_written array");
    assert!(
        entries.len() >= 2,
        "the fixture must carry several Python-written entries, not {}",
        entries.len()
    );
    // Both shapes the engine really writes: a bare string and a JSON object.
    let keys: Vec<&str> = entries
        .iter()
        .map(|entry| entry["key"].as_str().expect("key"))
        .collect();
    assert!(
        keys.contains(&"bluesky_app_password"),
        "the bare-string shape is missing: {keys:?}"
    );
    assert!(
        keys.contains(&"bluesky_session"),
        "the JSON-object shape is missing: {keys:?}"
    );
    for entry in entries {
        let ciphertext = entry["ciphertext"].as_str().expect("ciphertext");
        assert!(
            ciphertext.starts_with("gAAAAA"),
            "{} is not a Fernet token",
            entry["key"]
        );
    }
    let rust_written = &document["rust_written"];
    assert!(
        rust_written["ciphertext"]
            .as_str()
            .is_some_and(|token| token.starts_with("gAAAAA")),
        "the Rust-written direction is missing"
    );
    assert_eq!(
        rust_written["python_read_back"], rust_written["value"],
        "the fixture must record that the shipped Python store read the Rust bytes back"
    );
}

/// Direction 1: the shipped Python store wrote these; the Rust store reads them.
#[test]
fn python_written_entries_decrypt_in_rust() {
    let document = fixture();
    let entries: Vec<(String, String)> = document["python_written"]
        .as_array()
        .expect("python_written array")
        .iter()
        .map(|entry| {
            (
                entry["key"].as_str().expect("key").to_string(),
                entry["ciphertext"]
                    .as_str()
                    .expect("ciphertext")
                    .to_string(),
            )
        })
        .collect();
    let (store, dir) = profile("python-written", &document, &entries);

    for entry in document["python_written"].as_array().expect("entries") {
        let key = entry["key"].as_str().expect("key");
        let expected = entry["value"].as_str().expect("value");
        assert_eq!(
            store.retrieve_checked(key).expect("readable").as_deref(),
            Some(expected),
            "`{key}` did not decrypt to the value the Python store wrote"
        );
        // The folding accessor agrees, which is what the engine's own callers use.
        assert_eq!(store.retrieve(key).as_deref(), Some(expected));
    }

    // The store lists exactly the keys the Python store wrote.
    let mut expected_keys: Vec<String> = entries.iter().map(|(key, _)| key.clone()).collect();
    expected_keys.sort();
    assert_eq!(store.list_keys(), expected_keys);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Direction 2: the Rust writer's bytes are the bytes the Python store read.
#[test]
fn rust_written_bytes_are_what_python_read_back() {
    let document = fixture();
    let rust_written = &document["rust_written"];
    let key = rust_written["key"].as_str().expect("key");
    let value = rust_written["value"].as_str().expect("value");
    let recorded = rust_written["ciphertext"].as_str().expect("ciphertext");
    let timestamp = rust_written["timestamp"].as_u64().expect("timestamp");
    let iv_bytes = decode_hex(rust_written["iv_hex"].as_str().expect("iv_hex"));
    let iv: [u8; 16] = iv_bytes.as_slice().try_into().expect("a 16-byte IV");

    let secret = decode_hex(document["kdf_material_hex"].as_str().expect("secret"));
    let salt = decode_hex(document["kdf_salt_hex"].as_str().expect("salt"));

    // The Rust writer, byte for byte, from the fixture's own IV and timestamp.
    let sealed = seal_deterministic(&secret, &salt, value.as_bytes(), iv, timestamp).expect("seal");
    let sealed = String::from_utf8(sealed).expect("base64url is ASCII");
    assert_eq!(
        sealed, recorded,
        "the Rust writer no longer produces the bytes the shipped Python store read back"
    );

    // And the store reads its own writer's output back to the same value.
    let (store, dir) = profile(
        "rust-written",
        &document,
        &[(key.to_string(), sealed.clone())],
    );
    assert_eq!(
        store.retrieve_checked(key).expect("readable").as_deref(),
        Some(value),
        "the Rust store could not read the token it wrote"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The store must not create key material while reading: a status command that
/// did would leave a different profile behind than the one it inspected.
#[test]
fn reading_never_creates_key_material() {
    let document = fixture();
    let entries: Vec<(String, String)> = document["python_written"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|entry| {
            (
                entry["key"].as_str().expect("key").to_string(),
                entry["ciphertext"]
                    .as_str()
                    .expect("ciphertext")
                    .to_string(),
            )
        })
        .collect();
    let (store, dir) = profile("no-create", &document, &entries);
    let credentials = dir.join("credentials");
    std::fs::remove_file(credentials.join(SECRET_FILE)).expect("remove secret");
    std::fs::remove_file(credentials.join(SALT_FILE)).expect("remove salt");

    let key = entries[0].0.as_str();
    match store.retrieve_checked(key) {
        Err(ReadError::MissingKeyMaterial { path }) => {
            assert!(path.ends_with(format!("{key}.enc")), "{}", path.display());
        }
        other => panic!("expected MissingKeyMaterial, got {other:?}"),
    }
    assert!(
        !credentials.join(SECRET_FILE).exists(),
        "reading recreated .fallback_secret"
    );
    assert!(
        !credentials.join(SALT_FILE).exists(),
        "reading recreated .fallback_salt"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A profile the Python engine never wrote has no material, so nothing is
/// created and nothing is reported as unreadable.
#[test]
fn an_empty_profile_reads_as_absent() {
    let dir = std::env::temp_dir().join(format!(
        "xpst-round-trip-empty-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir).expect("create profile");
    let store = CredentialStore::new(&dir);
    assert_eq!(store.retrieve_checked("bluesky_app_password"), Ok(None));
    assert!(store.list_keys().is_empty());
    assert!(
        !Path::new(&dir).join("credentials").exists(),
        "a read must not create the credentials directory"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
