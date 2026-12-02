//! `xpst auth status` — the live authentication report.
//!
//! Parity target: `src/xpst/cli.py::_show_auth_status` (line 3839) →
//! `src/xpst/auth_status.py::collect_live_auth_status`.
//!
//! The document is assembled by [`xpst_surface::auth_status`] because the MCP
//! tool `xpst_auth_status` serves the same report and `xpst-mcp` cannot depend
//! on this crate. This module is the CLI's own surface: the config resolution,
//! the live probe, the `--refresh` half, the `--json` renderer and the plain-text
//! table.
//!
//! **This is the first command in the Rust engine that opens a socket.** The
//! probe is [`xpst_verify::LiveProbe`]: one identity request per platform, no
//! retries, no token refresh, and a credential shape the endpoint cannot use
//! (a browser cookie session) classified `unsupported` rather than failed.
//!
//! **Exit code.** `auth status` exits 0 whenever it produced its payload; the
//! verdict is the payload (each platform's badge), never the process status.
//! Non-zero is reserved for a config that will not load.
//!
//! **Divergences, recorded in the ledger note:** text mode renders plain lines
//! instead of Rich's table (`--json` is the parity surface), and a provider
//! whose credential is a browser session is `unsupported` for the read-only
//! identity call rather than probed through the library that owns the session.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use clap::ArgMatches;
use serde_json::Value;
use xpst_auth::refresh::{
    attempt_outcome, due_platforms, report_document, RefreshOutcome, DEFAULT_BASE_DELAY_SECONDS,
    DEFAULT_DEADLINE_SECONDS, DEFAULT_MAX_ATTEMPTS, DEFAULT_REFRESH_LEAD_SECONDS, REPORT_FILENAME,
};
use xpst_auth::Platform;
use xpst_surface::auth_status::{self, Surface};
use xpst_surface::config_view::ConfigView;
use xpst_verify::identity::CredentialInput;
use xpst_verify::live_probe::LiveProbe;
use xpst_verify::{HttpTransport, Transport};

use crate::commands::config_view;
use crate::output::{write_python_json_value, write_text};
use crate::{exit, flag, GlobalOptions};

/// Run `auth status` (the `auth` row's handler).
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let refresh = leaf.is_some_and(|m| flag(m, "opt:refresh"));
    run_with(global, leaf, refresh, out, err)
}

/// [`run`] with `--refresh` supplied by the caller.
///
/// `auth`'s dispatcher reads the flag itself so it can decide between the
/// report and the OAuth flows without re-parsing the matches.
pub fn run_with(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    refresh: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json_mode = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let dir = view.config_dir().to_path_buf();
    let now = jiff::Timestamp::now().as_second() as f64;

    // `--refresh` runs the bounded refresh job BEFORE probing, so a token that
    // is due is renewed first and the badge tells the truth about the refreshed
    // state. Skipped entirely when nothing is due (no network, no side effect).
    let refresh_report = if refresh {
        let report = refresh_due(&view, &dir, now);
        if let Some(document) = report_document(&report) {
            let path = dir.join(REPORT_FILENAME);
            if let Err(error) = write_0600(&path, &document) {
                let _ = writeln!(err, "Could not persist token refresh report: {error}");
            }
        }
        report
    } else {
        BTreeMap::new()
    };

    let transport = HttpTransport::new();
    let probe = LiveProbe {
        config_dir: &dir,
        transport: Some(&transport as &dyn Transport),
        timeout: Duration::from_secs(xpst_verify::LIVE_CHECK_TIMEOUT_SECONDS),
        now,
        ytdlp_path: xpst_surface::ytdlp::resolve_ytdlp_path(),
        inputs: credential_inputs(&view, &dir),
    };
    let mut payload = auth_status::build(&view, &dir, now, &probe, Surface::Cli);
    if refresh {
        if let Some(map) = payload.as_object_mut() {
            map.insert(
                "refresh".to_string(),
                auth_status::refresh_block(&refresh_report),
            );
        }
    }

    if json_mode {
        let _ = write_python_json_value(out, &payload);
    } else {
        let _ = write_text(out, &render_text(&payload, &refresh_report));
    }
    // The verdict is the payload, never the exit status.
    exit::SUCCESS
}

/// `refresh_due_tokens(config)`: the ported bounded refresh job.
///
/// The drivers are the shipped endpoints; a driver that needs a credential the
/// profile does not hold fails with the shipped sentence rather than reaching
/// the network, so an unconfigured profile produces the same report as Python's
/// without a request.
fn refresh_due(view: &ConfigView, dir: &Path, now: f64) -> BTreeMap<Platform, RefreshOutcome> {
    let facts = xpst_surface::auth_facts::provider_facts(view, dir);
    let targets = due_platforms(&facts, None, now, false, DEFAULT_REFRESH_LEAD_SECONDS);
    let mut report = BTreeMap::new();
    for (platform, _reason) in targets {
        let outcome = attempt_outcome(
            platform,
            DEFAULT_MAX_ATTEMPTS,
            DEFAULT_BASE_DELAY_SECONDS,
            DEFAULT_DEADLINE_SECONDS,
            now,
            || crate::commands::refresh_tokens::refresh_one(platform, view, dir),
            |delay| std::thread::sleep(Duration::from_secs_f64(delay)),
        );
        report.insert(platform, outcome);
    }
    report
}

/// The credential facts the identity planner reads, per platform.
///
/// Read from the same [`ConfigView`] the payload is built from, so the probe and
/// the report cannot disagree about which credential exists.
fn credential_inputs(view: &ConfigView, dir: &Path) -> BTreeMap<Platform, CredentialInput> {
    let mut inputs = BTreeMap::new();
    for platform in Platform::ALL {
        let name = platform.as_str();
        let path = |field: &str| {
            let value = view.text_or_empty(name, field);
            if value.is_empty() {
                None
            } else {
                Some(xpst_surface::auth_facts::expand_home_path(&value))
            }
        };
        let text = |field: &str| {
            view.text_or_empty(name, field)
                .trim()
                .to_string()
                .into_option()
        };
        let input = CredentialInput {
            enabled: if platform == Platform::Local {
                true
            } else {
                view.truthy(name, "enabled")
            },
            auth_mode: view.python_text(name, "auth_mode"),
            token_file: path("token_file").or_else(|| {
                // `accounts.youtube.token_file` defaults to the profile's own
                // credential file, so a profile that never wrote the field still
                // resolves the same path the shipped engine reads.
                (platform == Platform::YouTube)
                    .then(|| dir.join("credentials").join("youtube_token.json"))
            }),
            cookies_file: path("cookies_file"),
            session_file: path("session_file"),
            bearer_token: text("bearer_token"),
            graph_access_token: text("graph_access_token"),
            graph_ig_user_id: text("graph_ig_user_id"),
            bluesky_identifier: text("identifier"),
            bluesky_service: text("service"),
        };
        inputs.insert(platform, input);
    }
    inputs
}

/// `str.strip() or None` for an optional string.
trait IntoOption {
    fn into_option(self) -> Option<String>;
}

impl IntoOption for String {
    fn into_option(self) -> Option<String> {
        if self.is_empty() {
            None
        } else {
            Some(self)
        }
    }
}

/// The plain-text rendering (`--json` is the parity surface).
fn render_text(payload: &Value, refresh: &BTreeMap<Platform, RefreshOutcome>) -> String {
    let mut text = String::from("xPST Authentication Status\n\n");
    let storage = payload
        .get("credential_storage")
        .and_then(Value::as_str)
        .unwrap_or_default();
    text.push_str(&format!("Credential Storage: {storage}\n"));
    let stored = payload
        .get("stored_credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    text.push_str(&format!("Stored Credentials: {}\n", stored.len()));
    for key in &stored {
        if let Some(key) = key.as_str() {
            text.push_str(&format!("  🔑 {key}\n"));
        }
    }

    if !refresh.is_empty() {
        for (platform, outcome) in refresh {
            if outcome.ok {
                text.push_str(&format!("Refreshed {} access token\n", platform.as_str()));
            } else {
                text.push_str(&format!(
                    "Refresh failed for {}: {}\n",
                    platform.as_str(),
                    outcome.error.as_deref().unwrap_or("refresh failed")
                ));
            }
        }
    }

    text.push_str("\nPlatform Status:\n");
    if let Some(platforms) = payload.get("platforms").and_then(Value::as_object) {
        for (name, entry) in platforms {
            let badge = entry
                .get("badge_label")
                .and_then(Value::as_str)
                .or_else(|| entry.get("badge").and_then(Value::as_str))
                .unwrap_or("unknown");
            let quota = entry
                .get("quota_remaining")
                .map(render_quota)
                .unwrap_or_else(|| "N/A".to_string());
            let detail = entry
                .get("badge_reason")
                .and_then(Value::as_str)
                .or_else(|| entry.get("error").and_then(Value::as_str))
                .unwrap_or_default();
            text.push_str(&format!(
                "  {name}: {badge} (remaining {quota}){}\n",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" — {detail}")
                }
            ));
        }
    }

    // The forward-looking watchdog: what will break before the user notices.
    if let Some(health) = payload.get("credential_health") {
        let horizon = health
            .get("reauth_horizon_days")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let needs = health
            .get("needs_attention")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if needs.is_empty() {
            text.push_str(&format!(
                "\nNo credential needs attention within {horizon} days.\n"
            ));
        } else {
            text.push_str(&format!("\nNeeds attention (within {horizon} days):\n"));
            for item in needs {
                let platform = item.get("platform").and_then(Value::as_str).unwrap_or("");
                let attention = item
                    .get("attention")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let action = item
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("xpst connect {platform}"));
                text.push_str(&format!("  • {platform} — {attention}\n    {action}\n"));
            }
        }
        if let Some(unverifiable) = health.get("unverifiable").and_then(Value::as_array) {
            if !unverifiable.is_empty() {
                let names = unverifiable
                    .iter()
                    .filter_map(|item| item.get("platform").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(", ");
                text.push_str(&format!(
                    "Cannot warn ahead of time (provider reports no expiry): {names}\n"
                ));
            }
        }
    }
    text
}

/// `str(remaining)`, with `None` rendered as `N/A` (the shipped `get(..., "N/A")`).
fn render_quota(value: &Value) -> String {
    match value {
        Value::Null => "N/A".to_string(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_null_quota_renders_as_the_shipped_na() {
        assert_eq!(render_quota(&Value::Null), "N/A");
        assert_eq!(render_quota(&Value::from(5)), "5");
    }

    #[test]
    fn an_empty_string_is_not_a_credential() {
        assert_eq!(String::new().into_option(), None);
        assert_eq!("token".to_string().into_option(), Some("token".to_string()));
    }
}
