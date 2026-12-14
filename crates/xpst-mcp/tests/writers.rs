//! Behaviour of the local config writer, driven from a fixture profile.
//!
//! The wire bodies used to be pinned by `crates/xpst-cli/tests/mcp_stdio.rs`
//! against a capture from the shipped Python server; both were removed with the
//! parity harness (M0.2). These tests pin the FILESYSTEM effects, which a
//! payload cannot prove: which credential files a disconnect actually removed
//! and which it left alone.
//!
//! `messenger_set_rules` was the second writer here until M0.4 removed the
//! Messenger auto-replier from the Rust tree; its three tests went with it.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use xpst_mcp::registry::registry;
use xpst_mcp::{StorePaths, ToolContext};

fn profile(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture profile");
    dir
}

fn ctx(dir: &Path) -> ToolContext {
    ToolContext::new(StorePaths::at(dir))
}

fn call(ctx: &ToolContext, tool: &str, args: Value) -> Value {
    registry()
        .dispatch(ctx, tool, &args)
        .unwrap_or_else(|err| panic!("{tool} failed: {err}"))
}

/// [`call`] for a tool that answers an ERROR result carrying its own document.
///
/// A refusal is an error result, so the document is read from the error's text.
fn call_error_document(ctx: &ToolContext, tool: &str, args: &Value) -> Value {
    match registry().dispatch(ctx, tool, args) {
        Ok(payload) => panic!("{tool} answered a success payload instead of an error: {payload}"),
        Err(err) => {
            let text = err.to_string();
            serde_json::from_str(&text)
                .unwrap_or_else(|parse| panic!("{tool} error body is not JSON ({parse}): {text}"))
        }
    }
}

const CONNECTED_YOUTUBE: &str = "version: 4\n\
accounts:\n  youtube:\n    enabled: true\n    channel_id: chan-parity\n\
  messenger:\n    enabled: true\n    auto_reply: false\n    comment_reply_enabled: true\n";

/// Seed the credential store and the plaintext files a connected YouTube
/// profile holds, plus one artifact that is NOT YouTube's.
fn seed_connected(dir: &Path) {
    std::fs::write(dir.join("config.yaml"), CONNECTED_YOUTUBE).expect("seed config");
    let store = xpst_auth::credentials::CredentialStore::new(dir);
    store
        .store("youtube_token", "{\"token\": \"parity\"}")
        .expect("store youtube token");
    store
        .store("messenger_page_token", "parity-page-token")
        .expect("store messenger token");
    for name in [
        "credentials/youtube_token.json",
        "sessions/youtube-parity.json",
        "sessions/x-parity.json",
    ] {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("seed dir");
        std::fs::write(&path, "parity").expect("seed file");
    }
}

#[test]
fn disconnect_removes_only_the_platforms_own_artifacts() {
    let dir = profile("disconnect_youtube");
    seed_connected(&dir);

    let payload = call(
        &ctx(&dir),
        "xpst_disconnect",
        json!({"platform": "youtube"}),
    );

    assert_eq!(payload["success"], json!(true));
    assert_eq!(payload["disabled"], json!(true));
    assert_eq!(
        payload["removed"],
        json!([
            "youtube_token",
            "youtube_token.json",
            "sessions/youtube-parity.json"
        ])
    );
    // The store key, the plaintext token and the session artifact are gone...
    assert!(!dir.join("credentials/youtube_token.enc").exists());
    assert!(!dir.join("credentials/youtube_token.json").exists());
    assert!(!dir.join("sessions/youtube-parity.json").exists());
    // ...and everything that is not YouTube's survives.
    assert!(dir.join("sessions/x-parity.json").exists());
    assert!(dir.join("credentials/messenger_page_token.enc").exists());
    // The config says disabled, and the whole file was rewritten from the model.
    let config = std::fs::read_to_string(dir.join("config.yaml")).expect("config");
    assert!(
        config.contains("  youtube:\n    enabled: false\n"),
        "{config}"
    );
    assert!(config.contains("channel_id: chan-parity"), "{config}");
    // `save()` does not serialize `comment_reply_enabled`, but the writer
    // re-attaches every key the file has and the model does not — the shipped
    // engine deleted it, which is what made a disconnect destroy other
    // platforms' credentials. See `crates/xpst-surface/tests/config_save_preserves.rs`.
    assert!(
        config.contains("comment_reply_enabled: true"),
        "a save must not drop a key it does not own: {config}"
    );
}

#[test]
fn a_second_disconnect_finds_nothing_and_reports_not_disabled() {
    let dir = profile("disconnect_twice");
    seed_connected(&dir);
    call(
        &ctx(&dir),
        "xpst_disconnect",
        json!({"platform": "youtube"}),
    );

    let payload = call(
        &ctx(&dir),
        "xpst_disconnect",
        json!({"platform": "youtube"}),
    );
    assert_eq!(payload["success"], json!(true));
    assert_eq!(payload["removed"], json!([]));
    assert_eq!(payload["disabled"], json!(false));
}

#[test]
fn an_unknown_platform_touches_nothing() {
    let dir = profile("disconnect_unknown");
    seed_connected(&dir);
    let before = std::fs::read_to_string(dir.join("config.yaml")).expect("config");

    // An unknown platform is a refusal, so it is an ERROR result.
    let payload = call_error_document(&ctx(&dir), "xpst_disconnect", &json!({"platform": "nope"}));

    assert_eq!(payload["success"], json!(false));
    assert_eq!(payload["error"], json!("Unknown platform: nope"));
    assert_eq!(payload["removed"], json!([]));
    // The early return happens BEFORE the credential sweep and the config write.
    assert!(dir.join("credentials/youtube_token.enc").exists());
    assert!(dir.join("sessions/youtube-parity.json").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("config.yaml")).expect("config"),
        before
    );
}

#[test]
fn a_non_string_platform_is_echoed_raw_and_named_with_str() {
    let dir = profile("disconnect_number");
    seed_connected(&dir);

    let payload = call_error_document(&ctx(&dir), "xpst_disconnect", &json!({"platform": 5}));

    // Python echoes the argument it was given, not a coerced string.
    assert_eq!(payload["platform"], json!(5));
    assert_eq!(payload["error"], json!("Unknown platform: 5"));
}
