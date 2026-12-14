//! The secret never lands in the config file.
//!
//! The account sections carry a *reference* (`credential_ref`) and nothing
//! else: the app password and the access token live in the profile-path
//! credential store, `xpst_auth::credentials::CredentialStore` — the Fernet
//! store the shipped Python engine writes and reads back. This test wires the
//! two halves together the way a connect path will — store the secret through
//! the credential-store API, write the config, then look at the bytes on disk —
//! and asserts that no plaintext secret is among them.
//!
//! It is deliberately an integration test against the public API of both
//! crates: if a future change adds a field that can hold a secret, the
//! round-trip assertions below are what notice.

use tempfile::TempDir;
use xpst_auth::credentials::CredentialStore;
use xpst_config::{
    BlueskyAccount, ConfigDocument, Mapping, MastodonAccount, Value, BLUESKY_CREDENTIAL_KEY,
    MASTODON_CREDENTIAL_KEY,
};

/// Fictional credentials. Nothing here is a real account's secret.
const APP_PASSWORD: &str = "abcd-efgh-ijkl-mnop";
const MASTODON_TOKEN: &str = "fic-mastodon-access-token-0000000000";

/// The profile-path store, rooted at a throwaway profile. `new` takes the
/// config directory, not the credentials directory, because that is the
/// contract the engine's callers use.
fn store(dir: &std::path::Path) -> CredentialStore {
    CredentialStore::new(dir)
}

fn config_yaml() -> String {
    format!(
        r#"version: 4
accounts:
  youtube:
    enabled: true
  bluesky:
    enabled: true
    identifier: example.bsky.social
    service: https://bsky.social
    credential_ref: {BLUESKY_CREDENTIAL_KEY}
  mastodon:
    enabled: true
    instance: https://mastodon.example
    credential_ref: {MASTODON_CREDENTIAL_KEY}
"#
    )
}

#[test]
fn a_config_round_trip_keeps_both_secrets_out_of_the_file() {
    let dir = TempDir::new().expect("tempdir");
    let credentials = dir.path().join("credentials");

    // 1. The secret goes to the credential store, through its public API, in
    //    the shape the Python engine writes: a bare string under the key.
    let credentials_store = store(dir.path());
    credentials_store
        .store(BLUESKY_CREDENTIAL_KEY, APP_PASSWORD)
        .expect("store the app password");
    credentials_store
        .store(MASTODON_CREDENTIAL_KEY, MASTODON_TOKEN)
        .expect("store the access token");

    // 2. The config is written the way the engine would write it: references
    //    only, never the secret.
    let config_path = dir.path().join("config.yaml");
    std::fs::write(&config_path, config_yaml()).expect("write config");
    let on_disk = std::fs::read_to_string(&config_path).expect("read config");
    assert!(
        !on_disk.contains(APP_PASSWORD),
        "the app password reached config.yaml"
    );
    assert!(
        !on_disk.contains(MASTODON_TOKEN),
        "the access token reached config.yaml"
    );
    // It does carry the references, which is the whole design.
    assert!(on_disk.contains("credential_ref: bluesky_app_password"));
    assert!(on_disk.contains("credential_ref: mastodon_access_token"));

    // 3. Parse it typed, render it again, write it again — a full round trip.
    let document = ConfigDocument::read(&config_path).expect("read config document");
    let accounts = document.accounts().expect("typed accounts");
    let bluesky = accounts.bluesky.as_ref().expect("bluesky section");
    let mastodon = accounts.mastodon.as_ref().expect("mastodon section");
    assert_eq!(bluesky.credential_ref(), BLUESKY_CREDENTIAL_KEY);
    assert_eq!(mastodon.credential_ref(), MASTODON_CREDENTIAL_KEY);
    // Both sections are usable: the config is not the place a missing secret
    // is diagnosed (connect time is).
    assert_eq!(bluesky.validate(), Ok(()));
    assert_eq!(mastodon.validate(), Ok(()));

    let mut rewritten = Mapping::new();
    rewritten.insert(Value::String("version".into()), Value::Number(4.into()));
    let mut accounts_map = Mapping::new();
    accounts_map.insert(Value::String("bluesky".into()), bluesky.to_value());
    accounts_map.insert(Value::String("mastodon".into()), mastodon.to_value());
    rewritten.insert(
        Value::String("accounts".into()),
        Value::Mapping(accounts_map),
    );
    let rewritten_text =
        xpst_config::yaml::to_string(&Value::Mapping(rewritten)).expect("serialise");
    let rewritten_path = dir.path().join("config-round-trip.yaml");
    std::fs::write(&rewritten_path, &rewritten_text).expect("write round-tripped config");
    let written = std::fs::read_to_string(&rewritten_path).expect("read round-tripped config");

    assert!(
        !written.contains(APP_PASSWORD),
        "the app password survived the round trip into the file"
    );
    assert!(
        !written.contains(MASTODON_TOKEN),
        "the access token survived the round trip into the file"
    );

    let reread = ConfigDocument::read(&rewritten_path).expect("re-read");
    let reparsed = reread.accounts().expect("re-parse");
    assert_eq!(reparsed.bluesky.as_ref(), Some(bluesky));
    assert_eq!(reparsed.mastodon.as_ref(), Some(mastodon));

    // 4. The secret is still there — in the store, where it belongs.
    let reader = store(dir.path());
    assert_eq!(
        reader.retrieve(BLUESKY_CREDENTIAL_KEY).as_deref(),
        Some(APP_PASSWORD)
    );
    assert_eq!(
        reader.retrieve(MASTODON_CREDENTIAL_KEY).as_deref(),
        Some(MASTODON_TOKEN)
    );

    // 5. The encrypted entries themselves are not plaintext either, and they
    //    are the Fernet format the shipped Python engine reads back — not a
    //    second envelope that only this workspace understands.
    for key in [BLUESKY_CREDENTIAL_KEY, MASTODON_CREDENTIAL_KEY] {
        let path = credentials.join(format!("{key}.enc"));
        let raw = std::fs::read_to_string(&path).expect("read encrypted entry");
        assert!(
            raw.starts_with("gAAAAA"),
            "not a Fernet token: {key} starts with {:?}",
            &raw[..raw.len().min(8)]
        );
        assert!(!raw.contains(APP_PASSWORD), "plaintext in {key}.enc");
        assert!(!raw.contains(MASTODON_TOKEN), "plaintext in {key}.enc");
    }
}

#[test]
fn the_typed_sections_expose_no_field_that_could_hold_a_secret() {
    // The schema itself is the guarantee: assert the accepted key set, so
    // adding `app_password:` to the section fails here rather than leaking
    // later.
    for (section, keys) in [
        (
            BlueskyAccount::default().to_value(),
            vec!["enabled", "identifier", "service", "credential_ref"],
        ),
        (
            MastodonAccount::default().to_value(),
            vec!["enabled", "instance", "credential_ref"],
        ),
    ] {
        let found: Vec<&str> = section
            .as_mapping()
            .expect("mapping")
            .keys()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(found, keys);
        for key in found {
            assert!(
                !key.contains("password") && !key.contains("token") && !key.contains("secret"),
                "{key} can hold a secret, so a config file could carry one"
            );
        }
    }
}
