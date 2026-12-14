//! The config-shaped credential facts every auth surface builds from.
//!
//! `doctor`, `health` and (from tranche 3) `auth status` all answer questions
//! about the same accounts, so they must read the same facts. Python has one
//! builder (`xpst.auth_status._build_uploaders` + the config dataclasses) and
//! every surface consumes it; a second copy here would be a second opinion
//! about whether an account is configured — exactly the defect
//! `tests/test_status_surface_agreement.py` exists to prevent.
//!
//! Nothing here opens a socket. These are presence flags read off the config
//! document and the profile directory; the *verdict* comes from a
//! [`xpst_auth::ProbeSource`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use xpst_auth::badges::{RefreshRecord, REFRESH_FAILURE_TTL_SECONDS};
use xpst_auth::canonical::ProviderFacts;
use xpst_auth::{CredentialFacts, Platform};

use crate::config_view::ConfigView;

/// `os.path.expanduser` for the `~`-relative paths the config carries.
#[must_use]
pub fn expand_home_path(value: &str) -> PathBuf {
    PathBuf::from(xpst_config::expand_home(value))
}

/// The config-shaped credential facts for every provider, in catalog order.
///
/// `credentials_stored` / `token_configured` / `has_refresh_token` /
/// `expires_at` are filled from the stored YouTube token document, because
/// those are the facts the badge derivation needs and the config file does not
/// carry them.
#[must_use]
pub fn provider_facts(view: &ConfigView, dir: &Path) -> Vec<ProviderFacts> {
    Platform::ALL
        .into_iter()
        .map(|platform| {
            let name = platform.as_str();
            let enabled = if platform == Platform::Local {
                true
            } else {
                view.truthy(name, "enabled")
            };
            let path_exists = |field: &str| -> bool {
                let value = view.text_or_empty(name, field);
                !value.is_empty() && expand_home_path(&value).exists()
            };
            let mut facts = CredentialFacts {
                enabled,
                auth_mode: view.python_text(name, "auth_mode"),
                publish_mode: view.python_text(name, "publish_mode"),
                sandbox: view.truthy(name, "sandbox"),
                token_file_exists: path_exists("token_file"),
                token_document_present: youtube_token_document(view, dir).is_some(),
                cookies_file_exists: path_exists("cookies_file"),
                session_file_exists: path_exists("session_file"),
                local_path_exists: path_exists("path"),
                local_path: view.text_or_empty(name, "path"),
                browser_jar_exists: tiktok_browser_jar_exists(view, dir),
                cookies_from_browser: view.truthy(name, "cookies_from_browser"),
                username: view.truthy(name, "username"),
                identifier: view.truthy(name, "identifier"),
                client_key: view.truthy(name, "client_key"),
                access_token: view.truthy(name, "access_token"),
                refresh_token: view.truthy(name, "refresh_token"),
                api_key: view.truthy(name, "api_key"),
                api_secret: view.truthy(name, "api_secret"),
                access_token_secret: view.truthy(name, "access_token_secret"),
                bearer_token: view.truthy(name, "bearer_token"),
                graph_access_token: view.truthy(name, "graph_access_token"),
                graph_ig_user_id: view.truthy(name, "graph_ig_user_id"),
                threads_user_id: view.truthy(name, "threads_user_id"),
                page_id: view.truthy(name, "page_id"),
                page_access_token: view.truthy(name, "page_access_token"),
                credentials_stored: false,
                token_configured: false,
                has_refresh_token: false,
                expires_at: None,
                provider: view.python_text(name, "provider"),
                aggregator_account_id: view.text_or_empty(name, "aggregator.account_id"),
            };
            if platform == Platform::YouTube {
                if let Some(document) = youtube_token_document(view, dir) {
                    facts.has_refresh_token = document
                        .get("refresh_token")
                        .and_then(Value::as_str)
                        .is_some_and(|token| !token.is_empty());
                    facts.expires_at = document
                        .get("expiry")
                        .and_then(Value::as_str)
                        .and_then(parse_expiry);
                    facts.token_configured = true;
                }
            }
            ProviderFacts {
                platform,
                facts,
                account_type: view.text_or_empty("instagram", "account_type"),
                account_type_source: view.text_or_empty("instagram", "account_type_source"),
            }
        })
        .collect()
}

/// The stored YouTube token document, when one exists (`_youtube_token_document`).
///
/// The plaintext `token_file` first (the library-native file the runtime reads),
/// then the encrypted store's `youtube_token` entry.
#[must_use]
pub fn youtube_token_document(view: &ConfigView, dir: &Path) -> Option<Value> {
    let token_file = view.text_or_empty("youtube", "token_file");
    if !token_file.is_empty() {
        let path = expand_home_path(&token_file);
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
                return Some(Value::Object(map));
            }
        }
    }
    let encrypted = dir.join("credentials").join("youtube_token.enc");
    if !encrypted.exists() {
        return None;
    }
    let store = xpst_auth::credentials::CredentialStore::new(dir);
    store.retrieve_json("youtube_token")
}

/// TikTok's browser-mode cookie jar (configured path or the default).
#[must_use]
pub fn tiktok_browser_jar_exists(view: &ConfigView, dir: &Path) -> bool {
    let configured = view.text_or_empty("tiktok", "cookies_file");
    let jar = if configured.is_empty() {
        dir.join("credentials").join("tiktok_cookies.txt")
    } else {
        expand_home_path(&configured)
    };
    jar.exists()
}

/// The credential facts the identity planner reads, per platform.
///
/// One builder for both surfaces: the CLI's `auth status` and the
/// `xpst_auth_status` tool must not disagree about which credential exists, and
/// a second copy is exactly how they would.
///
/// `token_file` falls back to the profile's own `credentials/youtube_token.json`
/// because `accounts.youtube.token_file` defaults to that path, so a profile
/// that never wrote the field still resolves the file the shipped engine reads.
#[must_use]
pub fn credential_inputs(
    view: &ConfigView,
    dir: &Path,
) -> BTreeMap<Platform, xpst_auth::probe::identity::CredentialInput> {
    let mut inputs = BTreeMap::new();
    for platform in Platform::ALL {
        let name = platform.as_str();
        let path = |field: &str| {
            let value = view.text_or_empty(name, field);
            if value.is_empty() {
                None
            } else {
                Some(expand_home_path(&value))
            }
        };
        let text = |field: &str| {
            let value = view.text_or_empty(name, field).trim().to_string();
            if value.is_empty() {
                None
            } else {
                Some(value)
            }
        };
        inputs.insert(
            platform,
            xpst_auth::probe::identity::CredentialInput {
                enabled: if platform == Platform::Local {
                    true
                } else {
                    view.truthy(name, "enabled")
                },
                auth_mode: view.python_text(name, "auth_mode"),
                token_file: path("token_file").or_else(|| {
                    (platform == Platform::YouTube)
                        .then(|| dir.join("credentials").join("youtube_token.json"))
                }),
                cookies_file: path("cookies_file"),
                session_file: path("session_file"),
                bearer_token: text("bearer_token"),
                oauth1: {
                    // `_check_health_api_v2` reads the quartet off the config
                    // and signs with it when no bearer token exists. Built for
                    // every platform (the struct is per-platform) but only X's
                    // planner reads it.
                    let quartet = xpst_auth::probe::platform::OAuth1Credential::new(
                        view.text_or_empty(name, "api_key"),
                        view.text_or_empty(name, "api_secret"),
                        view.text_or_empty(name, "access_token"),
                        view.text_or_empty(name, "access_token_secret"),
                    );
                    quartet.is_complete().then(|| Box::new(quartet))
                },
                graph_access_token: text("graph_access_token"),
                graph_ig_user_id: text("graph_ig_user_id"),
                bluesky_identifier: text("identifier"),
                bluesky_service: text("service"),
                account_type: view.text_or_empty("instagram", "account_type"),
                account_type_source: view.text_or_empty("instagram", "account_type_source"),
                graph_api_base: xpst_auth::probe::identity::graph_api_base(),
            },
        );
    }
    inputs
}

/// `parse_expiry()`: a Google-style RFC3339 expiry string → epoch seconds.
#[must_use]
pub fn parse_expiry(text: &str) -> Option<f64> {
    let normalized = text.trim().replace('Z', "+00:00");
    if normalized.is_empty() {
        return None;
    }
    normalized
        .parse::<jiff::Timestamp>()
        .ok()
        .map(|stamp| stamp.as_second() as f64)
}

/// The persisted refresh report, filtered to failures still inside their TTL.
///
/// A failed automatic refresh must keep the badge at `needs_reauth` instead of
/// silently reverting to "expiring", so the report is read on every surface.
#[must_use]
pub fn refresh_records(dir: &Path, now: f64) -> BTreeMap<Platform, RefreshRecord> {
    let path = dir.join("token_refresh_report.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    let Some(entries) = payload.as_object() else {
        return BTreeMap::new();
    };
    let mut records = BTreeMap::new();
    for (name, entry) in entries {
        let Some(platform) = Platform::parse(name) else {
            continue;
        };
        let failed = entry.get("ok").and_then(Value::as_bool) == Some(false);
        if !failed {
            continue;
        }
        let refreshed_at = entry.get("refreshed_at").and_then(Value::as_f64);
        let fresh = refreshed_at
            .map(|refreshed_at| (now - refreshed_at) <= REFRESH_FAILURE_TTL_SECONDS)
            .unwrap_or(true);
        if !fresh {
            continue;
        }
        records.insert(
            platform,
            RefreshRecord {
                failed: true,
                attempts: entry.get("attempts").and_then(Value::as_u64).unwrap_or(0) as u32,
                error: entry
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
        );
    }
    records
}
