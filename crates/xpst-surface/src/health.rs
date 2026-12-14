//! `xpst health` — the connectivity report (`src/xpst/cli.py::health`).
//!
//! The command answers, in one payload: can this host reach the internet, what
//! does each source's download path look like, what is each provider's auth
//! truth, which circuit breakers are open, how much quota is left, how old the
//! stored sessions are, and whether anything is cooling down.
//!
//! **One fact, one answer.** Platform auth comes from the canonical collector
//! (`xpst_auth::canonical` over a [`ProbeSource`]), the same document `doctor`
//! and `auth status` render — `health` used to probe platforms on its own path,
//! which let it report a different verdict than `doctor` for the same account on
//! the same box (`tests/test_status_surface_agreement.py`). The cooldown view
//! comes from `xpst_limits::cooldowns`, which `doctor` and the
//! `xpst_rate_limit_status` tool also serve.
//!
//! **Honest `unavailable`.** The Rust engine has no live transports yet, so a
//! provider that HOLDS a credential is reported `unverified` (probe class
//! `unverified`, badge `unknown`) rather than guessed — the same placeholder
//! `doctor` uses. Nothing here invents a verdict it could not reach.
//!
//! **Exit code.** `health` exits 0 whenever it produced its payload; the
//! verdict is the payload (`network.online`, each platform's `state`), never the
//! process status. Non-zero is reserved for a config that will not load.
//!
//! **Divergences, recorded in the parity ledger, removed in M0.2:** text mode renders plain
//! sections instead of Rich's layout (`--json` is the parity surface), and a
//! credentialed provider is `unverified` rather than probed.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};
use xpst_auth::badges::attach_badge_truth;
use xpst_auth::canonical::{build_canonical_status, ProviderFacts};
use xpst_auth::probe::{OfflineProbe, ProbeSource};
use xpst_auth::Platform;

use crate::auth_facts::{provider_facts, refresh_records};
use crate::config_view::ConfigView;
use crate::net::check_network;
use crate::quota::Quotas;
use crate::session_health::{age_days, session_health};
use crate::ytdlp::{python_module_installed, resolve_ytdlp_path, yt_dlp_facts};

/// The facts a platform-level health entry carries, in display order.
///
/// Every one comes from the canonical entry — no surface may invent its own
/// version (`auth_status.PLATFORM_HEALTH_FIELDS`).
pub const PLATFORM_HEALTH_FIELDS: [&str; 25] = [
    "authenticated",
    "session_valid",
    "live_checked",
    "state",
    "auth_mode",
    "enabled",
    "error",
    "details",
    "probe_class",
    "probe_error",
    "probe_retryable",
    "session_age_days",
    "badge",
    "token_state",
    "badge_reason",
    "checked_at",
    "checked_at_iso",
    "check_age_seconds",
    "posting_destination",
    "posting_role",
    "posting_state",
    "posting_error",
    "can_post",
    "source_only",
    "posting_note",
];

/// `ALL_MEDIA_EXTENSIONS`: the suffixes the local source counts.
const ALL_MEDIA_EXTENSIONS: [&str; 15] = [
    ".mp4", ".mov", ".avi", ".mkv", ".webm", ".flv", ".wmv", ".m4v", ".jpg", ".jpeg", ".png",
    ".gif", ".webp", ".bmp", ".tiff",
];

/// Assemble the whole `health` payload.
///
/// Pure apart from the reads it names: the config view, the profile directory,
/// the state document, the quota ledger, the cooldown file and one TCP probe.
#[must_use]
pub fn build(view: &ConfigView, dir: &Path, now: f64) -> Value {
    build_with_ytdlp(view, dir, now, resolve_ytdlp_path())
}

/// [`build`] for a read-only caller: the quota ledger is converged in memory
/// but never written back.
///
/// `QuotaManager` rewrites `quotas.json` when it disagrees with config, which is
/// a write a read-only server must not perform. The payload is identical — the
/// convergence still happens, it just is not persisted.
#[must_use]
pub fn build_read_only(view: &ConfigView, dir: &Path, now: f64) -> Value {
    build_with_ytdlp_mode(view, dir, now, resolve_ytdlp_path(), true)
}

/// [`build`] with the `yt-dlp` binary supplied by the caller.
///
/// `resolve_ytdlp_path()` reads `XPST_YTDLP_PATH` from the process environment,
/// and the workspace forbids `unsafe`, so a test cannot set it. Injecting the
/// resolved path keeps the source rows a property of the fixture rather than of
/// the host's `PATH` — the same reason `doctor`'s probe takes its path as a
/// field.
#[must_use]
pub fn build_with_ytdlp(
    view: &ConfigView,
    dir: &Path,
    now: f64,
    ytdlp_path: Option<String>,
) -> Value {
    build_with_ytdlp_mode(view, dir, now, ytdlp_path, false)
}

/// [`build_with_ytdlp`] with the write mode passed in.
///
/// `read_only` skips the quota-ledger write-back; every other block is a read.
#[must_use]
pub fn build_with_ytdlp_mode(
    view: &ConfigView,
    dir: &Path,
    now: f64,
    ytdlp_path: Option<String>,
    read_only: bool,
) -> Value {
    let mut payload = Map::new();

    // 1. Sources. `engine.check_health(include_platforms=False)` still asks each
    //    source for its own verdict, and merges the persisted fetch-failure
    //    record so a source whose probe passes but whose pipeline is dead does
    //    not read green (issue #296).
    payload.insert(
        "sources".to_string(),
        sources(view, dir, ytdlp_path.clone()),
    );

    // 2. Platforms: the canonical collector, projected onto the health fields.
    //    The caller's `ytdlp_path` is threaded through: `platforms` used to
    //    re-resolve it from the process environment, which made the block a
    //    property of the host even when the caller had pinned one — and raced
    //    `ytdlp`'s own resolver test, which mutates that environment.
    payload.insert(
        "platforms".to_string(),
        platforms(view, dir, now, ytdlp_path.clone()),
    );

    // 3. Circuit breakers. `CircuitBreakerManager()` is constructed empty and
    //    nothing in a one-shot CLI run records a failure, so the shipped
    //    payload carries `{}` — reproduced rather than invented.
    payload.insert("circuit_breakers".to_string(), Value::Object(Map::new()));

    // 4. State statistics (`StateManager.get_statistics()`).
    let state = xpst_state::status::effective_state(dir);
    payload.insert("state".to_string(), xpst_state::status::statistics(&state));

    // 5. Quota. `QuotaManager(config_dir, config=config)` converges the ledger
    //    to config and rewrites it when it disagrees — a real side effect the
    //    shipped engine has, so it is reproduced rather than skipped. A
    //    read-only caller converges in memory only: the payload is the same and
    //    the operator's `quotas.json` is untouched.
    let mut quotas = Quotas::load(dir);
    if quotas.apply_config_limits(view) && !read_only {
        let _ = quotas.save(dir);
    }
    payload.insert(
        "quotas".to_string(),
        xpst_config::output::to_json(&quotas.status(&jiff::ZonedDateTime::now())),
    );

    // 6. Stored sessions (G53: an expired session otherwise fails silently).
    //    Python's dict keeps `PLAINTEXT_CREDENTIAL_FILES` order, so the block is
    //    built from that list rather than a sorted map.
    let sessions = session_health(dir);
    let mut session_map = Map::new();
    for (name, _) in crate::session_health::PLAINTEXT_CREDENTIAL_FILES {
        if let Some(entry) = sessions.get(name) {
            session_map.insert(
                name.to_string(),
                serde_json::json!({"present": entry.present, "age_days": entry.age_days}),
            );
        }
    }
    payload.insert("sessions".to_string(), Value::Object(session_map));

    // 7. Rate-limit cooldowns: local persisted state, no probe, no upload.
    payload.insert(
        "rate_limit_cooldowns".to_string(),
        xpst_limits::cooldown_report(
            Some(&dir.join(xpst_limits::COOLDOWN_FILENAME)),
            jiff::Timestamp::now(),
        ),
    );

    // 8. Connectivity, stated explicitly and last: without it every
    //    "not authenticated"/timeout above is ambiguous.
    payload.insert("network".to_string(), check_network().to_value());

    Value::Object(payload)
}

/// The `sources` block: one row per source the engine would build.
fn sources(view: &ConfigView, dir: &Path, ytdlp_path: Option<String>) -> Value {
    let ytdlp = ytdlp_path.unwrap_or_else(|| "yt-dlp".to_string());
    let mut rows: Vec<(String, Value)> = Vec::new();

    // `SourceService._init_sources`: TikTok is always attempted; the other three
    // only when the account is enabled AND has a username/channel; the local
    // source only when a path is configured.
    if view.truthy("tiktok", "enabled") {
        rows.push(("tiktok".to_string(), tiktok_source(view, &ytdlp)));
    }
    if view.truthy("youtube", "enabled") && view.truthy("youtube", "channel_id") {
        rows.push(("youtube".to_string(), youtube_source(view, &ytdlp)));
    }
    if view.truthy("x", "enabled") && view.truthy("x", "username") {
        rows.push(("x".to_string(), x_source(view, &ytdlp)));
    }
    if view.truthy("instagram", "enabled") && view.truthy("instagram", "username") {
        rows.push(("instagram".to_string(), instagram_source(view)));
    }
    let local_path = view.text_or_empty("local", "path");
    if !local_path.is_empty() {
        rows.push(("local".to_string(), local_source(&local_path)));
    }

    // Issue #296: merge the persisted fetch-failure record into the live
    // verdict, so a source whose probe passes but whose pipeline is dead reads
    // `degraded` instead of green.
    let persisted = state_source_health(dir);
    let mut map = Map::new();
    for (name, mut entry) in rows {
        if let Some(record) = persisted.get(&name) {
            if let Some(error) = record.get("last_error").and_then(Value::as_str) {
                if !error.is_empty() {
                    if let Some(object) = entry.as_object_mut() {
                        object.insert("last_fetch_error".to_string(), Value::from(error));
                        object.insert(
                            "last_fetch_error_at".to_string(),
                            record.get("last_error_at").cloned().unwrap_or(Value::Null),
                        );
                        object.insert(
                            "consecutive_fetch_failures".to_string(),
                            record
                                .get("consecutive_failures")
                                .cloned()
                                .unwrap_or_else(|| Value::from(0)),
                        );
                        if object.get("status").and_then(Value::as_str) == Some("ok") {
                            object.insert("status".to_string(), Value::from("degraded"));
                        }
                    }
                }
            }
        }
        map.insert(name, entry);
    }
    Value::Object(map)
}

/// `TikTokSource.check_health()`.
fn tiktok_source(view: &ConfigView, ytdlp: &str) -> Value {
    let (installed, version) = yt_dlp_facts(ytdlp);
    let username_configured = view.truthy("tiktok", "username");
    let cookies_available = view.truthy("tiktok", "cookies_from_browser") || {
        let file = view.text_or_empty("tiktok", "cookies_file");
        !file.is_empty() && crate::auth_facts::expand_home_path(&file).exists()
    };
    serde_json::json!({
        "source": "tiktok",
        "yt_dlp_installed": installed,
        "yt_dlp_version": version,
        "yt_dlp_path": ytdlp,
        "username_configured": username_configured,
        "username": view.python_text("tiktok", "username"),
        "cookies_available": cookies_available,
        "status": if installed && username_configured { "ok" } else { "error" },
    })
}

/// `YouTubeSource.check_health()`.
fn youtube_source(view: &ConfigView, ytdlp: &str) -> Value {
    let (installed, version) = yt_dlp_facts(ytdlp);
    let channel_configured =
        view.truthy("youtube", "channel_id") || view.truthy("youtube", "username");
    serde_json::json!({
        "source": "youtube",
        "yt_dlp_installed": installed,
        "yt_dlp_version": version,
        "yt_dlp_path": ytdlp,
        "channel_configured": channel_configured,
        "status": if installed { "ok" } else { "error" },
    })
}

/// `XSource.check_health()`.
fn x_source(view: &ConfigView, ytdlp: &str) -> Value {
    let (installed, version) = yt_dlp_facts(ytdlp);
    let cookies_file = view.text_or_empty("x", "cookies_file");
    let cookies_available =
        !cookies_file.is_empty() && crate::auth_facts::expand_home_path(&cookies_file).exists();
    serde_json::json!({
        "source": "x",
        "yt_dlp_installed": installed,
        "yt_dlp_version": version,
        "yt_dlp_path": ytdlp,
        "twikit_installed": python_module_installed("twikit"),
        "cookies_available": cookies_available,
        "username_configured": view.truthy("x", "username"),
        "status": if installed { "ok" } else { "error" },
    })
}

/// `InstagramSource.check_health()`.
fn instagram_source(view: &ConfigView) -> Value {
    let instagrapi_installed = python_module_installed("instagrapi");
    let session_file = view.text_or_empty("instagram", "session_file");
    let session_exists =
        !session_file.is_empty() && crate::auth_facts::expand_home_path(&session_file).exists();
    // `_get_client()` raises when the session file is missing, so `authenticated`
    // is false without a session — the shipped engine's own short-circuit.
    let authenticated = false;
    serde_json::json!({
        "source": "instagram",
        "instagrapi_installed": instagrapi_installed,
        "session_file_exists": session_exists,
        "authenticated": authenticated,
        "username_configured": view.truthy("instagram", "username"),
        "status": if instagrapi_installed && (authenticated || session_exists) { "ok" } else { "error" },
    })
}

/// `LocalSource.check_health()`.
fn local_source(path: &str) -> Value {
    let base = crate::auth_facts::expand_home_path(path);
    let path_exists = base.exists();
    let mut file_count = 0_u64;
    if path_exists && base.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&base) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if ALL_MEDIA_EXTENSIONS
                    .iter()
                    .any(|extension| name.ends_with(extension))
                {
                    file_count += 1;
                }
            }
        }
    }
    serde_json::json!({
        "source": "local",
        "path_configured": true,
        "path_exists": path_exists,
        "file_count": file_count,
        "status": if path_exists { "ok" } else { "error" },
    })
}

/// `state.json`'s `health.sources`, or empty when the file is absent/corrupt.
fn state_source_health(dir: &Path) -> BTreeMap<String, Value> {
    let path = dir.join("state.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    let Some(sources) = payload
        .get("health")
        .and_then(|health| health.get("sources"))
        .and_then(Value::as_object)
    else {
        return BTreeMap::new();
    };
    sources
        .iter()
        .map(|(name, entry)| (name.clone(), entry.clone()))
        .collect()
}

/// The `platforms` block: `platform_health_entries(collect_live_auth_status())`.
fn platforms(view: &ConfigView, dir: &Path, now: f64, ytdlp_path: Option<String>) -> Value {
    let facts = provider_facts(view, dir);
    let probe = OfflineProbe { ytdlp_path, now };
    let mut probes = probe.collect(&facts);

    // `collect_live_auth_status_async` copies the credential file's age onto the
    // raw entry, which the canonical builder then carries.
    for (platform, entry) in probes.iter_mut() {
        entry.session_age_days = credential_file_for(view, *platform)
            .as_deref()
            .and_then(|path| age_days(Some(path)));
    }

    let mut canonical = build_canonical_status(&facts, &probes);
    for (platform, entry) in canonical.iter_mut() {
        // Python copies `session_age_days` only when the raw entry carries it:
        // every probed provider does, the local source and Rumble do not.
        if *platform != Platform::Local && *platform != Platform::Rumble {
            let age = probes
                .get(platform)
                .and_then(|probe| probe.session_age_days);
            if let Some(map) = entry.as_object_mut() {
                map.insert(
                    "session_age_days".to_string(),
                    age.map_or(Value::Null, Value::from),
                );
            }
        }
    }
    let refresh = refresh_records(dir, now);
    attach_badge_truth(&mut canonical, &facts, now, &|platform| {
        refresh.get(&platform).cloned()
    });

    // `platform_health_entries`: every provider except the local source, in
    // canonical order, carrying only the fields the entry actually has.
    let mut map = Map::new();
    for (platform, entry) in &canonical {
        if *platform == Platform::Local {
            continue;
        }
        let Some(object) = entry.as_object() else {
            continue;
        };
        let mut projected = Map::new();
        for field in PLATFORM_HEALTH_FIELDS {
            if let Some(value) = object.get(field) {
                projected.insert(field.to_string(), value.clone());
            }
        }
        map.insert(platform.as_str().to_string(), Value::Object(projected));
    }
    Value::Object(map)
}

/// `_credential_file_for`: the primary credential file per platform.
fn credential_file_for(view: &ConfigView, platform: Platform) -> Option<String> {
    let field = match platform {
        Platform::YouTube => "token_file",
        Platform::X => "cookies_file",
        Platform::Instagram => "session_file",
        Platform::TikTok => "cookies_file",
        // Bluesky's credential is encrypted in the store, not a file on disk, so
        // there is no mtime to report. `None` rather than inventing one.
        _ => return None,
    };
    let value = view.text_or_empty(platform.as_str(), field);
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// The providers `health` reports on, in canonical order (every provider except
/// the local file source). Exposed for the text renderer.
#[must_use]
pub fn reported_platforms() -> Vec<Platform> {
    Platform::ALL
        .into_iter()
        .filter(|platform| *platform != Platform::Local)
        .collect()
}

/// `ProviderFacts` for one provider, for callers that need the raw facts.
#[must_use]
pub fn facts_for(view: &ConfigView, dir: &Path) -> Vec<ProviderFacts> {
    provider_facts(view, dir)
}
