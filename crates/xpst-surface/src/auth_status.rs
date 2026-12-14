//! `xpst auth status` — the live authentication report
//! (`src/xpst/cli.py::_show_auth_status` and
//! `src/xpst/mcp/server.py::_handle_auth_status`).
//!
//! One document, two surfaces, and the two are **not** the same document: the
//! CLI adds `providers` (an alias of `platforms`), `roles` and `checked_at`,
//! and the MCP tool adds `auto_reply` to Messenger and orders the platforms by
//! `token_state.PLATFORM_ORDER` instead of the canonical catalog order. Both
//! are reproduced here rather than reconciled, because an agent's parser has
//! seen each one.
//!
//! **The verdict comes from a [`ProbeSource`].** [`build`] takes one, so the
//! CLI passes a live probe and a test passes a scripted one; the assembly
//! cannot tell the difference. A provider that HOLDS a credential and has no
//! identity endpoint is reported `unverified` with a named reason — never
//! green, never invented.
//!
//! **Nothing here opens a socket.** The probe does, and only when the caller
//! supplies a transport.
//!
//! **Divergences, recorded in the parity ledger, removed in M0.2:**
//!
//! * Text mode renders plain lines instead of Rich's table (`--json` is the
//!   parity surface).
//! * `--refresh` runs the ported bounded refresh job (`xpst_auth::refresh`)
//!   before probing, exactly as the shipped command does; the report is the
//!   same document.
//! * A provider whose credential is a browser session (X cookies, Instagram
//!   instagrapi) is `unsupported` for the read-only identity call rather than
//!   probed through the library that owns the session.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value};
use xpst_auth::badges::attach_badge_truth;
use xpst_auth::canonical::{build_canonical_status, ProviderFacts};
use xpst_auth::credential_health::build_credential_health;
use xpst_auth::credentials::CredentialStore;
use xpst_auth::probe::live::LiveProbe;
use xpst_auth::probe::ProbeSource;
use xpst_auth::probe::{HttpTransport, Transport};
use xpst_auth::{Platform, TokenState};

use crate::auth_facts::{provider_facts, refresh_records};
use crate::config_view::ConfigView;
use crate::quota::Quotas;

/// The environment variable that opts `auth status` into the live probe.
///
/// The shipped command probes every configured provider on every run. The Rust
/// engine keeps that behind an explicit opt-in because it is the first command
/// in the engine that opens a socket, and a status read is exactly the kind of
/// thing a script or a dashboard calls on a timer. Without the variable the
/// report is the offline one: a credentialed provider answers the named
/// `unverified` placeholder instead of being probed.
///
/// The opt-in is an environment variable rather than a flag because the card
/// that wired this command forbids a new flag: `auth status` must answer to the
/// same command name and the same flags as the Python CLI, and `cargo xtask
/// parity` fails on any extra one. The probe's own binary used `--live` for
/// the same interlock; this is the same switch, spelled for a command that
/// cannot grow a flag.
pub const LIVE_PROBE_ENV: &str = "XPST_AUTH_STATUS_LIVE";

/// Whether the live probe is opted into (`XPST_AUTH_STATUS_LIVE`).
///
/// Truthy values are `1`, `true`, `yes` and `on`, case-insensitively — the same
/// set `xpst.utils.token_state._env_truthy` accepts for `XPST_USE_KEYRING`, so
/// an operator does not have to remember two conventions.
#[must_use]
pub fn live_probe_opted_in() -> bool {
    std::env::var(LIVE_PROBE_ENV)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// The live probe both surfaces hand [`build`]: one identity request per
/// platform, no retries, no token refresh.
///
/// This is the composition root, and it lives here — not in `xpst-cli` and not
/// in `xpst-mcp` — because `xpst-cli` depends on `xpst-mcp`, so a builder in
/// either crate would force the other to duplicate it. The CLI and the MCP tool
/// therefore cannot disagree about which credential exists, which transport
/// policy is used, or what the per-request ceiling is: they call this.
///
/// The client is built **inside** the per-request thread by [`HttpTransport`],
/// so constructing one from inside the MCP server's tokio worker does not block
/// that worker.
#[must_use]
pub fn live_probe<'a>(
    view: &ConfigView,
    dir: &'a Path,
    now: f64,
    transport: &'a HttpTransport,
) -> LiveProbe<'a> {
    LiveProbe {
        config_dir: dir,
        transport: Some(transport as &dyn Transport),
        timeout: Duration::from_secs(xpst_auth::probe::LIVE_CHECK_TIMEOUT_SECONDS),
        now,
        ytdlp_path: crate::ytdlp::resolve_ytdlp_path(),
        inputs: crate::auth_facts::credential_inputs(view, dir),
    }
}

/// The probe for a caller that has NOT opted into the live check.
///
/// Same composition root, same credential inputs, same ceiling — only the
/// transport is absent, which is what makes every verdict offline. A
/// credentialed provider then answers the named `unverified` placeholder
/// (`probe_class: unverified`, a `probe_error` naming the reason,
/// `probe_retryable: true`, badge `unknown`) rather than being probed, and a
/// provider with no credential answers the shipped local sentence. Nothing
/// opens a socket.
#[must_use]
pub fn offline_probe<'a>(view: &ConfigView, dir: &'a Path, now: f64) -> LiveProbe<'a> {
    LiveProbe {
        config_dir: dir,
        transport: None,
        timeout: Duration::from_secs(xpst_auth::probe::LIVE_CHECK_TIMEOUT_SECONDS),
        now,
        ytdlp_path: crate::ytdlp::resolve_ytdlp_path(),
        inputs: crate::auth_facts::credential_inputs(view, dir),
    }
}

/// The CLI's own platform order — a hardcoded list in `_show_auth_status`, NOT
/// the canonical catalog order (TikTok comes before Threads, and Bluesky last).
pub const CLI_PLATFORM_ORDER: [Platform; 9] = [
    Platform::YouTube,
    Platform::X,
    Platform::Instagram,
    Platform::TikTok,
    Platform::Threads,
    Platform::Facebook,
    Platform::Messenger,
    Platform::Bluesky,
    Platform::Local,
];

/// `token_state.PLATFORM_ORDER`: the order the MCP tool reports platforms in.
pub const PLATFORM_ORDER: [Platform; 8] = [
    Platform::YouTube,
    Platform::X,
    Platform::Instagram,
    Platform::Bluesky,
    Platform::TikTok,
    Platform::Threads,
    Platform::Facebook,
    Platform::Messenger,
];

/// `data["roles"]` — the role vocabulary the CLI advertises.
pub const ROLES: [&str; 4] = ["source", "video_destination", "messaging", "analytics"];

/// Which surface is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// `xpst auth status --json`.
    Cli,
    /// The `xpst_auth_status` MCP tool.
    Mcp,
}

/// The credential-store label each surface prints.
///
/// The two strings differ in the shipped engine (`"File Storage (fallback)"`
/// for the CLI, `"File Storage (encrypted fallback)"` for the tool), so they are
/// a property of the surface rather than of the store.
#[must_use]
pub fn credential_storage(surface: Surface) -> &'static str {
    if xpst_auth::credentials::keyring_enabled() {
        return "OS Keychain";
    }
    match surface {
        Surface::Cli => "File Storage (fallback)",
        Surface::Mcp => "File Storage (encrypted fallback)",
    }
}

/// The store key each platform's credential lives under.
fn store_key(platform: &str) -> Option<&'static str> {
    Some(match platform {
        "youtube" => "youtube_token",
        "x" => "x_cookies",
        "instagram" => "instagram_session",
        "tiktok" => "tiktok_cookies",
        "threads" => "threads_access_token",
        "facebook" => "facebook_page_token",
        "messenger" => "messenger_page_token",
        "bluesky" => "bluesky_app_password",
        _ => return None,
    })
}

/// Whether the store holds a value for `platform` (`bool(creds)`).
fn credential_stored(store: &CredentialStore, platform: &str) -> bool {
    let Some(key) = store_key(platform) else {
        return false;
    };
    let json = matches!(platform, "x" | "instagram" | "tiktok");
    if json {
        store.retrieve_json(key).is_some()
    } else {
        store.retrieve(key).is_some()
    }
}

/// Assemble the `auth status` document.
///
/// `probe` supplies the live verdicts; `now` is the instant the report is
/// stamped with. The quota ledger is converged to config first, because the
/// shipped `QuotaManager(config_dir, config=config)` does exactly that and
/// rewrites the file when it disagrees.
#[must_use]
pub fn build(
    view: &ConfigView,
    dir: &Path,
    now: f64,
    probe: &dyn ProbeSource,
    surface: Surface,
) -> Value {
    build_with_mode(view, dir, now, probe, surface, false)
}

/// [`build`] with the write mode passed in.
///
/// `read_only` skips the quota-ledger write-back. The convergence still happens
/// in memory, so the document is identical; only the persisted file is left
/// alone.
#[must_use]
pub fn build_with_mode(
    view: &ConfigView,
    dir: &Path,
    now: f64,
    probe: &dyn ProbeSource,
    surface: Surface,
    read_only: bool,
) -> Value {
    let facts = provider_facts(view, dir);
    let mut probes = probe.collect(&facts);

    // `collect_live_auth_status_async` copies the credential file's age onto the
    // raw entry, which the canonical builder then carries.
    for (platform, entry) in probes.iter_mut() {
        entry.session_age_days = credential_file_for(view, *platform)
            .as_deref()
            .and_then(|path| crate::session_health::age_days(Some(path)));
    }

    let mut canonical = build_canonical_status(&facts, &probes);
    for (platform, entry) in canonical.iter_mut() {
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

    let store = CredentialStore::new(dir);
    let stored_keys = store.list_keys();

    // `QuotaManager(config.config_dir)` — note the missing `config=` argument:
    // `auth status` reads the usage ledger as it stands and does NOT converge it
    // to `config.rate_limits`, so a fresh profile reports the four default rows
    // and `null` for Threads and Facebook. `health` passes the config and does
    // converge; the two commands deliberately disagree here.
    //
    // The MCP tool is the exception: `_handle_auth_status` builds
    // `QuotaManager(config.config_dir)` too, but the Python MCP server has
    // already materialized the first-run config by then, so its ledger carries
    // the six `rate_limits` rows and Threads/Facebook answer a number. The
    // surface therefore decides whether the ledger is converged.
    let mut quotas = Quotas::load(dir);
    if surface == Surface::Mcp && quotas.apply_config_limits(view) && !read_only {
        // The shipped `QuotaManager` writes the converged ledger back; a status
        // read that skipped the write would report a different document on the
        // next call. A read-only server converges in memory only.
        let _ = quotas.save(dir);
    }
    let quota_now = jiff::ZonedDateTime::now();
    let mut quota_remaining: BTreeMap<String, Value> = BTreeMap::new();
    for platform in Platform::ALL {
        let name = platform.as_str();
        let remaining = quotas.remaining_today(name, &quota_now);
        quota_remaining.insert(name.to_string(), remaining.map_or(Value::Null, Value::from));
    }

    let mut platforms = Map::new();

    for (platform, entry) in &canonical {
        let name = platform.as_str();
        // Rumble is in the canonical catalog but NOT in the CLI's document:
        // `_show_auth_status` iterates a hardcoded list that omits it. The MCP
        // tool iterates `PLATFORM_ORDER` plus everything the collector produced,
        // so it DOES carry Rumble. Reproduced per surface rather than "fixed" —
        // a surface that adds a provider the shipped one omits is a different
        // document.
        if *platform == Platform::Rumble && surface == Surface::Cli {
            continue;
        }
        let mut info = entry.clone();
        let Some(map) = info.as_object_mut() else {
            continue;
        };
        // The CLI's two leading columns, in the shipped order.
        if surface == Surface::Cli {
            let mut ordered = Map::new();
            ordered.insert(
                "credentials_stored".to_string(),
                Value::Bool(credential_stored(&store, name)),
            );
            ordered.insert(
                "quota_remaining".to_string(),
                quota_remaining.get(name).cloned().unwrap_or(Value::Null),
            );
            for (key, value) in map.iter() {
                ordered.insert(key.clone(), value.clone());
            }
            *map = ordered;
        } else {
            map.insert(
                "quota_remaining".to_string(),
                quota_remaining.get(name).cloned().unwrap_or(Value::Null),
            );
            if name == "messenger" {
                // Kept for clients that used it: the opt-in auto-reply switch is
                // not an auth fact and never implies a working connection.
                map.insert(
                    "auto_reply".to_string(),
                    Value::Bool(view.truthy("messenger", "auto_reply")),
                );
            }
        }
        platforms.insert(name.to_string(), info);
    }

    // Each surface has its OWN platform order, and the credential watchdog is
    // built from the ordered map, so the two documents disagree about both.
    // The CLI iterates a hardcoded list; the tool iterates `PLATFORM_ORDER` and
    // then appends whatever else the collector produced.
    let platforms = match surface {
        Surface::Cli => {
            let mut ordered = Map::new();
            for platform in CLI_PLATFORM_ORDER {
                if let Some(entry) = platforms.get(platform.as_str()) {
                    ordered.insert(platform.as_str().to_string(), entry.clone());
                }
            }
            for (name, entry) in &platforms {
                if !ordered.contains_key(name) {
                    ordered.insert(name.clone(), entry.clone());
                }
            }
            ordered
        }
        Surface::Mcp => {
            let mut ordered = Map::new();
            for platform in PLATFORM_ORDER {
                if let Some(entry) = platforms.get(platform.as_str()) {
                    ordered.insert(platform.as_str().to_string(), entry.clone());
                }
            }
            for (name, entry) in &platforms {
                if !ordered.contains_key(name) {
                    ordered.insert(name.clone(), entry.clone());
                }
            }
            ordered
        }
    };

    // `badges` and `checked_at` are derived from the ORDERED map, because the
    // shipped loop that builds them iterates `data["platforms"]` — so the badge
    // map's key order is the surface's platform order, not the catalog's.
    let mut badges = Map::new();
    let mut checked_at: Option<f64> = None;
    for (name, entry) in &platforms {
        if let Some(badge) = entry.get("badge").and_then(Value::as_str) {
            if !badge.is_empty() {
                badges.insert(name.clone(), Value::String(badge.to_string()));
            }
        }
        if let Some(stamp) = entry.get("checked_at").and_then(Value::as_f64) {
            checked_at = Some(checked_at.map_or(stamp, |current: f64| current.max(stamp)));
        }
    }

    let mut payload = Map::new();
    payload.insert(
        "credential_storage".to_string(),
        Value::String(credential_storage(surface).to_string()),
    );
    payload.insert(
        "stored_credentials".to_string(),
        Value::Array(stored_keys.into_iter().map(Value::String).collect()),
    );
    payload.insert("platforms".to_string(), Value::Object(platforms.clone()));
    payload.insert("badges".to_string(), Value::Object(badges));

    if surface == Surface::Cli {
        // `data["providers"] = data["platforms"]` — the same object, twice.
        payload.insert("providers".to_string(), Value::Object(platforms.clone()));
        payload.insert(
            "roles".to_string(),
            Value::Array(ROLES.iter().map(|role| Value::from(*role)).collect()),
        );
    }

    // The forward-looking watchdog, derived from the badges above: no extra
    // probing, no invented deadlines.
    //
    // The two surfaces hand it DIFFERENT maps, and the difference is visible:
    // the CLI passes `data["platforms"]` (its own hardcoded order, no Rumble),
    // while the MCP tool passes its `platforms` dict — `PLATFORM_ORDER` plus
    // Rumble and the local source — so the tool's `entries` list carries Rumble
    // and the CLI's does not. Reproduced per surface.
    let entries: Vec<(String, Value)> = platforms
        .iter()
        .map(|(name, entry)| (name.clone(), entry.clone()))
        .collect();
    // The two surfaces order the tail differently, and the difference is a
    // property of each handler's own `json.dumps` call: the CLI appends the
    // watchdog FIRST and then stamps `checked_at`/`checked_at_iso`, while the
    // tool stamps first and appends the watchdog last. Both are reproduced.
    if surface == Surface::Cli {
        payload.insert(
            "credential_health".to_string(),
            build_credential_health(&entries, now),
        );
    }

    payload.insert(
        "checked_at".to_string(),
        checked_at.map_or(Value::Null, |stamp| {
            serde_json::Number::from_f64(stamp).map_or(Value::Null, Value::Number)
        }),
    );
    if let Some(stamp) = checked_at {
        if let Some(iso) = xpst_auth::iso_timestamp(Some(stamp)) {
            payload.insert("checked_at_iso".to_string(), Value::String(iso));
        }
    }
    if surface == Surface::Mcp {
        payload.insert(
            "credential_health".to_string(),
            build_credential_health(&entries, now),
        );
    }

    Value::Object(payload)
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

/// The `--refresh` block: the ported bounded refresh job's report.
///
/// `auth status --refresh` runs `refresh_due_tokens` BEFORE probing, so a token
/// that is due is renewed first and the badge tells the truth about the
/// refreshed state. The job itself is `xpst_auth::refresh`; this is only the
/// payload key.
#[must_use]
pub fn refresh_block(report: &BTreeMap<Platform, xpst_auth::refresh::RefreshOutcome>) -> Value {
    let mut refreshed = Map::new();
    for (platform, outcome) in report {
        refreshed.insert(platform.as_str().to_string(), outcome.to_value());
    }
    Value::Object(refreshed)
}

/// The platforms the report covers, in canonical order.
#[must_use]
pub fn reported_platforms() -> Vec<Platform> {
    Platform::ALL.to_vec()
}

/// The token state a platform's badge reports, for a text renderer.
#[must_use]
pub fn token_state_of(entry: &Value) -> Option<TokenState> {
    entry
        .get("token_state")
        .and_then(Value::as_str)
        .and_then(TokenState::parse)
}

/// The facts the probe is built from, exposed for a caller that needs them.
#[must_use]
pub fn facts_for(view: &ConfigView, dir: &Path) -> Vec<ProviderFacts> {
    provider_facts(view, dir)
}
