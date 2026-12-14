//! `xpst refresh-tokens` — bounded, non-interactive token refresh.
//!
//! Parity target: `src/xpst/cli.py::refresh_tokens` → `src/xpst/token_refresh.py`.
//! The decision half (which platforms are due, the retry arithmetic, the report
//! document, the redactor) lives in [`xpst_auth::refresh`]; this module is the
//! CLI's own surface: config resolution, the three provider drivers, the
//! `--json` renderer and the plain-text lines.
//!
//! **Nothing happens when nothing is due.** That is the common case, it makes
//! the command safe to run from cron, and it is why an empty report writes no
//! `token_refresh.json` at all.
//!
//! **Exit code.** `refresh-tokens` exits 0 whenever it produced its report; a
//! failed refresh is a row in the payload, not a process status. Non-zero is
//! reserved for a config that will not load — the same contract `doctor` and
//! `health` keep.
//!
//! **Divergences, recorded in the parity ledger, removed in M0.2:**
//!
//! * Text mode renders plain lines instead of Rich's markup (`--json` is the
//!   parity surface).
//! * The three drivers are the shipped endpoints, but a driver that needs a
//!   credential the profile does not hold fails with the shipped sentence
//!   rather than reaching the network — so an unconfigured profile produces the
//!   same report as Python's, without a request.
//! * `refreshed_at` is stamped from the injected clock rather than `time.time()`,
//!   so a test can pin it. The field's presence and type are identical.
//!
//! **State safety.** A refresh REWRITES a credential file the operator shares
//! with other lanes, which is why this command is opt-in by name and never runs
//! as a side effect of a status read. It writes only the platform's own
//! credential entry and the 0600 report; it never posts, never schedules and
//! never touches `state.json`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use clap::ArgMatches;
use serde_json::Value;
use xpst_auth::refresh::{
    attempt_outcome, due_platforms, report_document, DueReason, RefreshOutcome,
    DEFAULT_BASE_DELAY_SECONDS, DEFAULT_DEADLINE_SECONDS, DEFAULT_MAX_ATTEMPTS,
    DEFAULT_REFRESH_LEAD_SECONDS, REPORT_FILENAME,
};
use xpst_auth::{CredentialStore, Platform};

use crate::clickargs::{leaf_float, leaf_integer};
use crate::commands::config_view;
use crate::output::{write_python_json_value, write_text};
use crate::{exit, flag, leaf_string, GlobalOptions};

/// `THREADS_API_BASE` / `THREADS_API_VERSION` (`src/xpst/platforms/threads.py`).
const THREADS_REFRESH_URL: &str = "https://graph.threads.net/v1.0/refresh_access_token";
/// `TIKTOK_API_BASE` (`src/xpst/platforms/tiktok.py`).
const TIKTOK_REFRESH_URL: &str = "https://open.tiktokapis.com/v2/oauth/refresh_token/";
/// `https://oauth2.googleapis.com/token` — the Google token endpoint.
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Run `refresh-tokens`.
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json_mode = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let dir = view.config_dir().to_path_buf();

    // Click converts these before the body runs; `leaf_integer` reproduces its
    // `int()` (whitespace, sign, underscores) and its `IntRange(1, 10)` bound.
    let max_attempts = leaf_integer(leaf, "opt:max-attempts")
        .unwrap_or(i64::from(DEFAULT_MAX_ATTEMPTS))
        .clamp(1, 10) as u32;
    let deadline = leaf_float(leaf, "opt:deadline").unwrap_or(DEFAULT_DEADLINE_SECONDS);
    let force = leaf.is_some_and(|matches| flag(matches, "opt:force"));
    let only = leaf_string(leaf, "opt:platform");

    let facts = xpst_surface::auth_facts::provider_facts(&view, &dir);
    let now = jiff::Timestamp::now().as_second() as f64;

    // `platforms = [platform] if platform else None` — an explicit platform is
    // attempted whether or not it is due, and is then filtered to the driver
    // set exactly as Python does.
    let targets: Vec<Platform> = match only.as_deref() {
        Some(name) => Platform::ALL
            .into_iter()
            .filter(|platform| platform.as_str() == name.trim())
            .filter(|platform| {
                xpst_auth::refresh::REFRESHABLE
                    .iter()
                    .any(|candidate| candidate == platform)
            })
            .collect(),
        None => due_platforms(&facts, None, now, force, DEFAULT_REFRESH_LEAD_SECONDS)
            .into_iter()
            .map(|(platform, _reason)| platform)
            .collect(),
    };

    let mut report: BTreeMap<Platform, RefreshOutcome> = BTreeMap::new();
    for platform in targets {
        let outcome = attempt_outcome(
            platform,
            max_attempts,
            DEFAULT_BASE_DELAY_SECONDS,
            deadline,
            now,
            || refresh_one(platform, &view, &dir),
            |delay| std::thread::sleep(std::time::Duration::from_secs_f64(delay)),
        );
        report.insert(platform, outcome);
    }

    // `save_refresh_report` — 0600, and nothing at all for an empty report.
    if let Some(document) = report_document(&report) {
        let path = dir.join(REPORT_FILENAME);
        if let Err(error) = write_0600(&path, &document) {
            let _ = writeln!(err, "Could not persist token refresh report: {error}");
        }
    }

    if json_mode {
        let _ = write_python_json_value(out, &payload(&report));
    } else {
        let _ = write_text(out, &render_text(&report));
    }
    // The verdict is the report, never the exit status.
    exit::SUCCESS
}

/// `{"refreshed": report, "attempted": sorted(report), "count": len(report)}`.
fn payload(report: &BTreeMap<Platform, RefreshOutcome>) -> Value {
    let mut refreshed = serde_json::Map::new();
    for (platform, outcome) in report {
        refreshed.insert(platform.as_str().to_string(), outcome.to_value());
    }
    // `sorted(report)` — the key list, which is a different order from the
    // document's own (Python dicts keep insertion order, `sorted` does not).
    let mut attempted: Vec<String> = report
        .keys()
        .map(|platform| platform.as_str().to_string())
        .collect();
    attempted.sort();
    serde_json::json!({
        "refreshed": Value::Object(refreshed),
        "attempted": attempted,
        "count": report.len(),
    })
}

/// The plain-text rendering (`--json` is the parity surface).
fn render_text(report: &BTreeMap<Platform, RefreshOutcome>) -> String {
    if report.is_empty() {
        return "No token was due for refresh.\n".to_string();
    }
    let mut text = String::new();
    for (platform, outcome) in report {
        if outcome.ok {
            text.push_str(&format!(
                "Refreshed {} access token ({})\n",
                platform.as_str(),
                outcome.reason
            ));
        } else {
            text.push_str(&format!(
                "Refresh failed for {}: {}\n",
                platform.as_str(),
                outcome.error.as_deref().unwrap_or("refresh failed")
            ));
        }
    }
    let failed: Vec<&str> = report
        .iter()
        .filter(|(_, outcome)| !outcome.ok)
        .map(|(platform, _)| platform.as_str())
        .collect();
    if let Some(first) = failed.first() {
        text.push_str(&format!(
            "\nStill broken: {}. Reconnect with `xpst connect {first}`.\n",
            failed.join(", ")
        ));
    }
    text
}

/// Write a file with mode 0600 (`write_text_0600`).
fn write_0600(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(text.as_bytes())
}

/// One platform's refresh, as the shipped driver does it.
///
/// Each arm reproduces the Python driver's own preconditions and its own error
/// sentence, so an unconfigured profile produces the same report without a
/// request. The request itself is a single POST to the documented endpoint; a
/// non-2xx is the driver's failure, which the caller redacts and retries.
pub(crate) fn refresh_one(
    platform: Platform,
    view: &config_view::ConfigView,
    dir: &Path,
) -> Result<(), String> {
    match platform {
        Platform::YouTube => refresh_youtube(view, dir),
        Platform::Threads => refresh_threads(view, dir),
        Platform::TikTok => refresh_tiktok(view, dir),
        // `REFRESHABLE` is the only set the caller iterates, so this is
        // unreachable by construction rather than by convention.
        other => Err(format!("{} has no refresh path", other.as_str())),
    }
}

/// `refresh_youtube_token` — the Google token endpoint, then persist.
fn refresh_youtube(view: &config_view::ConfigView, dir: &Path) -> Result<(), String> {
    let token_file = view.text_or_empty("youtube", "token_file");
    let path = if token_file.is_empty() {
        None
    } else {
        Some(xpst_surface::auth_facts::expand_home_path(&token_file))
    };
    let document = path
        .as_ref()
        .filter(|path| path.exists())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .or_else(|| {
            CredentialStore::new(dir)
                .retrieve("youtube_token")
                .filter(|text| !text.is_empty())
        })
        .ok_or_else(|| {
            "ValueError: no stored YouTube token to refresh — run: xpst connect youtube".to_string()
        })?;
    let parsed: Value =
        serde_json::from_str(&document).map_err(|error| format!("ValueError: {error}"))?;
    let refresh_token = parsed
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            "ValueError: stored YouTube token has no refresh token — run: xpst connect youtube"
                .to_string()
        })?;
    let client_id = parsed
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let client_secret = parsed
        .get("client_secret")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
        xpst_provider::http::form_encode_component(refresh_token),
        xpst_provider::http::form_encode_component(client_id),
        xpst_provider::http::form_encode_component(client_secret),
    );
    let response = post_form(GOOGLE_TOKEN_URL, &body)?;
    let access_token = response
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| "ValueError: Google refresh returned no access_token".to_string())?;

    // `creds.to_json()` — the same document with the new access token and
    // expiry, written back to the file AND the encrypted store.
    let mut updated = parsed.clone();
    if let Some(map) = updated.as_object_mut() {
        map.insert("token".to_string(), Value::String(access_token.to_string()));
        if let Some(expires_in) = response.get("expires_in").and_then(Value::as_i64) {
            let expiry = jiff::Timestamp::now().as_second() + expires_in;
            let stamp = jiff::Timestamp::from_second(expiry)
                .ok()
                .map(|stamp| stamp.to_zoned_datetime(jiff::tz::TimeZone::UTC))
                .map(|zoned| zoned.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
                .unwrap_or_default();
            map.insert("expiry".to_string(), Value::String(stamp));
        }
    }
    let rendered = serde_json::to_string(&updated).map_err(|error| error.to_string())?;
    if let Some(path) = path {
        write_0600(&path, &rendered).map_err(|error| error.to_string())?;
    }
    CredentialStore::new(dir)
        .store("youtube_token", &rendered)
        .map_err(|error| format!("ValueError: {error}"))
}

/// `refresh_threads_token` — the long-lived-token exchange.
fn refresh_threads(_view: &config_view::ConfigView, dir: &Path) -> Result<(), String> {
    let store = CredentialStore::new(dir);
    let token = store
        .retrieve("threads_access_token")
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "ValueError: no stored Threads token to refresh".to_string())?;
    let url = format!(
        "{THREADS_REFRESH_URL}?grant_type=th_refresh_token&access_token={}",
        xpst_provider::http::query_encode_component(&token)
    );
    let response = post_form(&url, "")?;
    let new_token = response
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "ValueError: threads refresh returned no token".to_string())?;
    store
        .store("threads_access_token", new_token)
        .map_err(|error| format!("ValueError: {error}"))
}

/// `refresh_tiktok_token` — the Content Posting API refresh.
fn refresh_tiktok(view: &config_view::ConfigView, dir: &Path) -> Result<(), String> {
    let client_key = view.text_or_empty("tiktok", "client_key");
    let client_secret = view.text_or_empty("tiktok", "client_secret");
    let refresh_token = view.text_or_empty("tiktok", "refresh_token");
    if client_key.is_empty() || client_secret.is_empty() || refresh_token.is_empty() {
        return Err(
            "ValueError: TIKTOK_REFRESH_NOT_CONFIGURED: client_key, client_secret, and \
             refresh_token are required to refresh the access token."
                .to_string(),
        );
    }
    let body = format!(
        "client_key={}&client_secret={}&grant_type=refresh_token&refresh_token={}",
        xpst_provider::http::form_encode_component(&client_key),
        xpst_provider::http::form_encode_component(&client_secret),
        xpst_provider::http::form_encode_component(&refresh_token),
    );
    let response = post_form(TIKTOK_REFRESH_URL, &body)?;
    let token = response
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            "ValueError: TIKTOK_REFRESH_ERROR: No access_token in response".to_string()
        })?;
    CredentialStore::new(dir)
        .store("tiktok_access_token", token)
        .map_err(|error| format!("ValueError: {error}"))
}

/// One form POST, parsed as JSON.
///
/// `reqwest`'s blocking client owns one runtime on a background thread for the
/// process's lifetime, which is why the CLI stays synchronous. A non-2xx is the
/// driver's failure with the status in the sentence — never a synthesised body.
fn post_form(url: &str, body: &str) -> Result<Value, String> {
    let client = xpst_provider::http::ReqwestBlockingAdapter::new(
        &xpst_provider::http::ClientConfig::for_destination(),
    )
    .map_err(|failure| format!("RuntimeError: {failure}"))?;
    let request =
        xpst_provider::http::PreparedRequest::new(xpst_provider::http::HttpMethod::Post, url)
            .with_header("Content-Type", "application/x-www-form-urlencoded")
            .with_body(body.as_bytes().to_vec());
    use xpst_provider::http::BlockingHttpAdapter as _;
    let response = client
        .execute(request)
        .map_err(|failure| format!("RuntimeError: {failure}"))?;
    if !response.is_success() {
        return Err(format!(
            "RuntimeError: HTTP {}: {}",
            response.status,
            response.body_text()
        ));
    }
    serde_json::from_str(&response.body_text()).map_err(|error| format!("RuntimeError: {error}"))
}

/// The `DueReason` a platform was selected for, for the text renderer's own
/// explanation. Unused by the payload (Python's does not carry it) but kept so
/// a future `--explain` has one source.
#[allow(dead_code)]
fn describe(reason: DueReason) -> &'static str {
    match reason {
        DueReason::Forced => "forced",
        DueReason::ExpiryInsideLead => "expiry inside the lead window",
        DueReason::BadgeExpiring => "badge reports expiring",
    }
}
