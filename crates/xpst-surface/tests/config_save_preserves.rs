//! A config save must never destroy a field it does not own.
//!
//! `xpst disconnect <platform>` and the `xpst_disconnect` MCP tool persist by
//! rewriting the whole `config.yaml`. The writer used to rebuild that document
//! from the captured dataclass defaults plus a hand-written list of fields
//! `_merge_config` copies across, which meant every field the list did not name
//! was deleted from the operator's file. `DROPPED_BY_SAVE` recorded seventeen of
//! them — including the X OAuth 1.0a key/secret/access-token triple and the
//! Bluesky app password — so disconnecting Instagram destroyed a working X and
//! Bluesky setup. That is data loss, not parity.
//!
//! These tests are the contract the fix has to satisfy:
//!
//! * disconnecting one platform leaves every other platform's credentials, and
//!   every field the writer does not own, byte-identical;
//! * a save round-trips a full config — save, re-read, save again, same bytes;
//! * the writer still does its own job: `enabled` flips, credential paths are
//!   rebased onto the profile, `~`/`$VAR` expand, validation still refuses a bad
//!   document, and the TikTok client secret still migrates into the store.
//!
//! Every credential value here is synthetic and shaped like the real thing only
//! so a leak is obvious in a diff. Nothing in this file is a live secret.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use xpst_config::Value;
use xpst_surface::config_save::{render, save_document, write, SaveRequest};
use xpst_surface::disconnect::disconnect;

/// A scratch profile under the test binary's own temp dir.
///
/// `CARGO_TARGET_TMPDIR` is per-binary and cleaned by `cargo clean`, so two
/// concurrent test binaries never share a directory.
fn profile(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("preserve-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch profile");
    dir
}

fn parse(text: &str) -> Value {
    xpst_config::yaml::from_str(text).expect("synthetic config parses")
}

fn get<'a>(document: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut current = document;
    for segment in path {
        current = current.get(segment)?;
    }
    Some(current)
}

fn text_at(document: &Value, path: &[&str]) -> Option<String> {
    get(document, path)
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// A config for two connected platforms plus every field the old writer dropped.
///
/// The shape is the operator's, not the model's: X is on OAuth 1.0a (so the
/// four credential slots are populated), Bluesky has an app password, YouTube
/// has a non-default `video_mode`, Rumble and Mastodon sections exist, and there
/// is one extension key no version of xPST has ever known about.
const TWO_PLATFORMS: &str = r#"
version: 4
accounts:
  youtube:
    enabled: true
    channel_id: synthetic-channel-0000
    video_mode: shorts_only
  x:
    enabled: true
    username: synthetic-handle
    auth_mode: oauth1
    api_key: synthetic-x-api-key-0000
    api_secret: synthetic-x-api-secret-0000
    access_token: synthetic-x-access-token-0000
    access_token_secret: synthetic-x-access-token-secret-0000
    bearer_token: synthetic-x-bearer-0000
    max_video_duration_seconds: 140
  instagram:
    enabled: true
    username: synthetic-ig
  bluesky:
    enabled: true
    identifier: synthetic.bsky.social
    app_password: synthetic-bsky-app-password-0000
  rumble:
    enabled: true
    api_url: https://rumble.example.invalid/api
    handoff_dir: /synthetic/handoff
  mastodon:
    enabled: true
    instance: https://mastodon.example.invalid
    credential_ref: mastodon_access_token
video:
  encoding:
    youtube:
      two_pass: true
      hw_encoder: nvenc
      resolution: 1080
extensions:
  operator_note: keep me
  future_feature:
    nested: 42
"#;

fn request<'a>(
    config_dir: &'a Path,
    home: &'a Path,
    env: &'a dyn Fn(&str) -> Option<String>,
    store: &'a dyn Fn(&str, &str, &str) -> bool,
) -> SaveRequest<'a> {
    SaveRequest {
        config_dir,
        home,
        env,
        store_secret: store,
    }
}

/// The card's reproduction: disconnect one platform, prove the others survive.
///
/// Before the fix this failed on the first assertion — `accounts.x.api_key`,
/// `api_secret`, `access_token`, `access_token_secret`, `bearer_token`,
/// `max_video_duration_seconds`, `accounts.bluesky.app_password`,
/// `accounts.youtube.video_mode`, the whole `accounts.rumble` and
/// `accounts.mastodon` sections and the `extensions` block were all deleted.
#[test]
fn disconnecting_one_platform_keeps_every_other_platforms_credentials() {
    let dir = profile("disconnect-keeps-others");
    let config_dir = dir.join("profile");
    let home = dir.join("home");
    std::fs::create_dir_all(&config_dir).expect("profile dir");
    std::fs::create_dir_all(&home).expect("home dir");

    let path = config_dir.join("config.yaml");
    std::fs::write(&path, TWO_PLATFORMS).expect("seed config.yaml");

    let env = |_: &str| None;
    let store = |_: &str, _: &str, _: &str| true;
    let request = request(&config_dir, &home, &env, &store);

    let seed = parse(TWO_PLATFORMS);
    let outcome =
        disconnect(&Value::from("instagram"), Some(&seed), &request).expect("disconnect succeeds");
    assert!(outcome.success, "disconnect reported failure: {outcome:?}");
    assert!(
        outcome.disabled,
        "instagram was enabled and must be disabled"
    );

    let written = std::fs::read_to_string(&path).expect("config.yaml was written");
    let after = parse(&written);

    // The platform that was disconnected is disabled, and nothing else about it
    // is invented or removed.
    assert_eq!(
        get(&after, &["accounts", "instagram", "enabled"]),
        Some(&Value::Bool(false)),
        "disconnect must flip the platform's own enabled flag"
    );
    assert_eq!(
        text_at(&after, &["accounts", "instagram", "username"]).as_deref(),
        Some("synthetic-ig"),
        "disconnect must not touch the platform's other fields"
    );

    // X: the OAuth 1.0a credential quadruple is what `build_live_adapter` reads.
    for (field, expected) in [
        ("api_key", "synthetic-x-api-key-0000"),
        ("api_secret", "synthetic-x-api-secret-0000"),
        ("access_token", "synthetic-x-access-token-0000"),
        (
            "access_token_secret",
            "synthetic-x-access-token-secret-0000",
        ),
        ("bearer_token", "synthetic-x-bearer-0000"),
        ("username", "synthetic-handle"),
        ("auth_mode", "oauth1"),
    ] {
        assert_eq!(
            text_at(&after, &["accounts", "x", field]).as_deref(),
            Some(expected),
            "accounts.x.{field} was destroyed by an unrelated disconnect"
        );
    }
    assert_eq!(
        get(&after, &["accounts", "x", "max_video_duration_seconds"]),
        Some(&Value::Number(140.into())),
        "accounts.x.max_video_duration_seconds was destroyed"
    );
    assert_eq!(
        get(&after, &["accounts", "x", "enabled"]),
        Some(&Value::Bool(true)),
        "X must stay enabled"
    );

    // Bluesky: the app password is the only way in.
    assert_eq!(
        text_at(&after, &["accounts", "bluesky", "app_password"]).as_deref(),
        Some("synthetic-bsky-app-password-0000"),
        "accounts.bluesky.app_password was destroyed"
    );
    assert_eq!(
        text_at(&after, &["accounts", "bluesky", "identifier"]).as_deref(),
        Some("synthetic.bsky.social")
    );

    // YouTube: `video_mode` is a real setting the old writer dropped.
    assert_eq!(
        text_at(&after, &["accounts", "youtube", "video_mode"]).as_deref(),
        Some("shorts_only"),
        "accounts.youtube.video_mode was destroyed"
    );
    assert_eq!(
        text_at(&after, &["accounts", "youtube", "channel_id"]).as_deref(),
        Some("synthetic-channel-0000")
    );

    // Rumble and Mastodon: whole sections the old writer deleted.
    assert_eq!(
        text_at(&after, &["accounts", "rumble", "api_url"]).as_deref(),
        Some("https://rumble.example.invalid/api"),
        "accounts.rumble was destroyed"
    );
    assert_eq!(
        text_at(&after, &["accounts", "rumble", "handoff_dir"]).as_deref(),
        Some("/synthetic/handoff")
    );
    assert_eq!(
        text_at(&after, &["accounts", "mastodon", "instance"]).as_deref(),
        Some("https://mastodon.example.invalid"),
        "accounts.mastodon was destroyed"
    );

    // The encoding block: `two_pass`/`hw_encoder` are dropped by the old writer.
    assert_eq!(
        get(&after, &["video", "encoding", "youtube", "two_pass"]),
        Some(&Value::Bool(true)),
        "video.encoding.youtube.two_pass was destroyed"
    );
    assert_eq!(
        text_at(&after, &["video", "encoding", "youtube", "hw_encoder"]).as_deref(),
        Some("nvenc"),
        "video.encoding.youtube.hw_encoder was destroyed"
    );

    // An extension key no xPST version knows about must survive a save.
    assert_eq!(
        text_at(&after, &["extensions", "operator_note"]).as_deref(),
        Some("keep me"),
        "an unknown extension key was destroyed"
    );
    assert_eq!(
        get(&after, &["extensions", "future_feature", "nested"]),
        Some(&Value::Number(42.into()))
    );
}

/// A save must round-trip a full config: save, re-read, save again, same bytes.
///
/// This is the property the old writer could not have: it rebuilt the document
/// from a fixed model, so the second save was stable but the first one had
/// already thrown the operator's fields away.
#[test]
fn a_save_round_trips_a_full_config() {
    let dir = profile("round-trip");
    let config_dir = dir.join("profile");
    let home = dir.join("home");
    std::fs::create_dir_all(&config_dir).expect("profile dir");
    std::fs::create_dir_all(&home).expect("home dir");

    let env = |_: &str| None;
    let store = |_: &str, _: &str, _: &str| true;
    let request = request(&config_dir, &home, &env, &store);

    let seed = parse(TWO_PLATFORMS);
    let first = save_document(Some(&seed), &request).expect("first save");
    let first_bytes = render(&first);

    // Re-read what was written, exactly as the next command would.
    let reloaded = parse(&first_bytes);
    let second = save_document(Some(&reloaded), &request).expect("second save");
    let second_bytes = render(&second);

    assert_eq!(
        first_bytes, second_bytes,
        "a save is not idempotent: the second save changed the document"
    );

    // And the round trip is lossless against the seed, field for field.
    let seed_flat = flatten(&seed);
    let after_flat = flatten(&first);
    let lost: Vec<&String> = seed_flat
        .keys()
        .filter(|path| !after_flat.contains_key(*path))
        .collect();
    assert!(
        lost.is_empty(),
        "the save dropped {} field(s) the operator had set: {lost:?}",
        lost.len()
    );
    for (path, value) in &seed_flat {
        assert_eq!(after_flat.get(path), Some(value), "the save changed {path}");
    }
}

/// Every field the old writer dropped, one row each, so a regression names it.
///
/// The list is the old `DROPPED_BY_SAVE` table plus `accounts.mastodon`, which
/// the audit found was deleted without ever being listed.
#[test]
fn every_field_the_old_writer_dropped_survives_a_save() {
    let dir = profile("dropped-fields");
    let config_dir = dir.join("profile");
    let home = dir.join("home");
    std::fs::create_dir_all(&config_dir).expect("profile dir");
    std::fs::create_dir_all(&home).expect("home dir");

    let env = |_: &str| None;
    let store = |_: &str, _: &str, _: &str| true;
    let request = request(&config_dir, &home, &env, &store);

    let seed = parse(TWO_PLATFORMS);
    let document = save_document(Some(&seed), &request).expect("save");

    let rows: &[(&[&str], Value)] = &[
        (
            &["accounts", "x", "api_key"],
            Value::from("synthetic-x-api-key-0000"),
        ),
        (
            &["accounts", "x", "api_secret"],
            Value::from("synthetic-x-api-secret-0000"),
        ),
        (
            &["accounts", "x", "access_token"],
            Value::from("synthetic-x-access-token-0000"),
        ),
        (
            &["accounts", "x", "access_token_secret"],
            Value::from("synthetic-x-access-token-secret-0000"),
        ),
        (
            &["accounts", "x", "bearer_token"],
            Value::from("synthetic-x-bearer-0000"),
        ),
        (
            &["accounts", "x", "max_video_duration_seconds"],
            Value::Number(140.into()),
        ),
        (
            &["accounts", "bluesky", "app_password"],
            Value::from("synthetic-bsky-app-password-0000"),
        ),
        (
            &["accounts", "youtube", "video_mode"],
            Value::from("shorts_only"),
        ),
        (
            &["video", "encoding", "youtube", "two_pass"],
            Value::Bool(true),
        ),
        (
            &["video", "encoding", "youtube", "hw_encoder"],
            Value::from("nvenc"),
        ),
        (
            &["accounts", "rumble", "api_url"],
            Value::from("https://rumble.example.invalid/api"),
        ),
        (
            &["accounts", "mastodon", "instance"],
            Value::from("https://mastodon.example.invalid"),
        ),
    ];
    for (path, expected) in rows {
        assert_eq!(
            get(&document, path),
            Some(expected),
            "{} was dropped by the save",
            path.join(".")
        );
    }
}

/// The writer still does its own job: rebase, expand, validate, migrate.
///
/// A surgical writer that stopped rebasing credential paths would point a
/// sandboxed profile at the operator's real `~/.xpst`, which is the failure the
/// rebase exists to prevent.
#[test]
fn the_writer_still_rebases_expands_validates_and_migrates() {
    let dir = profile("still-owns-its-fields");
    let config_dir = dir.join("profile");
    let home = dir.join("home");
    std::fs::create_dir_all(&config_dir).expect("profile dir");
    std::fs::create_dir_all(&home).expect("home dir");

    let seed = parse(
        r#"
version: 4
accounts:
  youtube:
    enabled: true
    token_file: ~/.xpst/credentials/youtube_token.json
  x:
    enabled: true
    cookies_file: $XPST_SYNTHETIC_ROOT/credentials/x_cookies.json
  tiktok:
    client_secret: synthetic-tiktok-client-secret-0000
monitoring:
  log_file: ~/.xpst/logs/xpst.log
video:
  download_dir: ~/.xpst/downloads
"#,
    );

    let env = |name: &str| match name {
        "XPST_SYNTHETIC_ROOT" => Some("/synthetic/root".to_string()),
        _ => None,
    };
    let stored = RefCell::new(Vec::new());
    let store = |dir: &str, key: &str, value: &str| {
        stored
            .borrow_mut()
            .push((dir.to_string(), key.to_string(), value.to_string()));
        true
    };
    let request = request(&config_dir, &home, &env, &store);
    let document = save_document(Some(&seed), &request).expect("save");

    // `~/.xpst/...` moves onto the explicit profile directory.
    assert_eq!(
        text_at(&document, &["accounts", "youtube", "token_file"]).as_deref(),
        Some(
            config_dir
                .join("credentials/youtube_token.json")
                .display()
                .to_string()
                .as_str()
        ),
        "the credential path was not rebased onto the profile"
    );
    assert_eq!(
        text_at(&document, &["monitoring", "log_file"]).as_deref(),
        Some(
            config_dir
                .join("logs/xpst.log")
                .display()
                .to_string()
                .as_str()
        ),
        "monitoring.log_file was not rebased"
    );
    assert_eq!(
        text_at(&document, &["video", "download_dir"]).as_deref(),
        Some(config_dir.join("downloads").display().to_string().as_str()),
        "video.download_dir was not rebased"
    );

    // `$VAR` expansion still runs.
    assert_eq!(
        text_at(&document, &["accounts", "x", "cookies_file"]).as_deref(),
        Some("/synthetic/root/credentials/x_cookies.json"),
        "the $VAR in a credential path was not expanded"
    );

    // The TikTok client secret still migrates into the encrypted store and the
    // YAML slot is blanked.
    assert_eq!(
        stored.borrow().as_slice(),
        &[(
            config_dir.display().to_string(),
            "tiktok_client_secret".to_string(),
            "synthetic-tiktok-client-secret-0000".to_string()
        )],
        "the TikTok client secret did not reach the credential store"
    );
    assert_eq!(
        text_at(&document, &["accounts", "tiktok", "client_secret"]).as_deref(),
        Some(""),
        "the migrated secret must be blanked in the file"
    );
}

/// An `XPST_*` override for a field the model does not serialize must not be
/// baked into `config.yaml`.
///
/// The shipped engine set the dataclass field and `save()` then dropped it, so
/// the override never reached the file. The preservation pass must not change
/// that: it runs after the overrides, so a field with no slot keeps the FILE's
/// value. Without that ordering a `disconnect` run with `XPST_X_API_KEY`
/// exported would write the environment's secret into the operator's config.
#[test]
fn an_env_override_for_an_unserialized_field_does_not_reach_the_file() {
    let dir = profile("env-does-not-leak");
    let config_dir = dir.join("profile");
    let home = dir.join("home");
    std::fs::create_dir_all(&config_dir).expect("profile dir");
    std::fs::create_dir_all(&home).expect("home dir");

    let seed = parse(
        r#"
version: 4
accounts:
  x:
    enabled: true
    api_key: from-file-0000
  instagram:
    enabled: true
"#,
    );

    let env = |name: &str| match name {
        "XPST_X_API_KEY" => Some("from-env-9999".to_string()),
        _ => None,
    };
    let store = |_: &str, _: &str, _: &str| true;
    let request = request(&config_dir, &home, &env, &store);
    let document = save_document(Some(&seed), &request).expect("save");

    assert_eq!(
        text_at(&document, &["accounts", "x", "api_key"]).as_deref(),
        Some("from-file-0000"),
        "the environment's XPST_X_API_KEY was written into config.yaml"
    );
}

/// Validation still refuses a document the loader would refuse.
#[test]
fn a_document_that_fails_validation_is_still_refused() {
    let dir = profile("validation");
    let config_dir = dir.join("profile");
    let home = dir.join("home");
    std::fs::create_dir_all(&config_dir).expect("profile dir");
    std::fs::create_dir_all(&home).expect("home dir");

    let seed = parse("version: 4\nschedule:\n  check_interval: 5\n");
    let env = |_: &str| None;
    let store = |_: &str, _: &str, _: &str| true;
    let request = request(&config_dir, &home, &env, &store);

    let error = save_document(Some(&seed), &request).expect_err("must refuse");
    assert!(
        error.contains("Check interval must be at least 60 seconds"),
        "unexpected error: {error}"
    );
}

/// The written file is owner-only, and a save leaves no temp file behind.
#[test]
fn the_written_file_is_owner_only() {
    let dir = profile("permissions");
    let config_dir = dir.join("profile");
    let home = dir.join("home");
    std::fs::create_dir_all(&config_dir).expect("profile dir");
    std::fs::create_dir_all(&home).expect("home dir");

    let env = |_: &str| None;
    let store = |_: &str, _: &str, _: &str| true;
    let request = request(&config_dir, &home, &env, &store);

    let seed = parse(TWO_PLATFORMS);
    let document = save_document(Some(&seed), &request).expect("save");
    let path = config_dir.join("config.yaml");
    write(&path, &document).expect("write");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "config.yaml must be owner-only");
    }

    let leftovers: Vec<String> = std::fs::read_dir(&config_dir)
        .expect("read profile")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );
}

/// Dotted-path → JSON scalar map, so a diff names the field that moved.
fn flatten(value: &Value) -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut out = std::collections::BTreeMap::new();
    walk(value, "", &mut out);
    out
}

fn walk(
    value: &Value,
    prefix: &str,
    out: &mut std::collections::BTreeMap<String, serde_json::Value>,
) {
    match value {
        Value::Mapping(map) => {
            for (key, item) in map.iter() {
                let key = key.as_str().unwrap_or_default();
                let path = if prefix.is_empty() {
                    key.to_string()
                } else {
                    format!("{prefix}.{key}")
                };
                walk(item, &path, out);
            }
        }
        other => {
            out.insert(prefix.to_string(), xpst_config::output::to_json(other));
        }
    }
}
