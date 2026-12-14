//! `xpst health` — the connectivity report (`src/xpst/cli.py::health`).
//!
//! The payload is assembled by [`xpst_surface::health`] because the MCP tool
//! `xpst_health` serves the same document and `xpst-mcp` cannot depend on this
//! crate. This module is the CLI's own surface: the config resolution, the
//! `--json` renderer and the plain-text sections.
//!
//! **Exit code.** `health` exits 0 whenever it produced its payload; the verdict
//! is the payload (`network.online`, each platform's `state`), never the process
//! status. Non-zero is reserved for a config that will not load.
//!
//! **Divergences, recorded in the parity ledger, removed in M0.2:** text mode renders plain
//! sections instead of Rich's layout (`--json` is the parity surface), and a
//! provider that HOLDS a credential is reported `unverified` rather than probed
//! — the Rust engine has no live transport yet, and inventing a verdict is the
//! bug this surface exists to prevent.

use std::io::Write;

use clap::ArgMatches;
use serde_json::Value;

use crate::commands::config_view::{self, ConfigView};
use crate::output::{write_python_json_value, write_text};
use crate::{exit, flag, GlobalOptions};

/// Run `health`.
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
    let now = jiff::Timestamp::now().as_second() as f64;
    let payload = xpst_surface::health::build(&view, &dir, now);

    if json_mode {
        let _ = write_python_json_value(out, &payload);
    } else {
        let _ = write_text(out, &render_text(&payload, &view));
    }
    // The verdict is the payload, never the exit status (see the module doc).
    exit::SUCCESS
}

/// Plain-text rendering of the same payload.
///
/// The `--json` document is the contract; this is the human view, and it says
/// the same facts in the same order the shipped command does.
///
/// The `Notifications:` block is the one section the payload does not carry:
/// Python reads it straight off the loaded config (`config.notifications`), so
/// it is rendered from the same [`ConfigView`] the payload was built from.
fn render_text(payload: &Value, view: &ConfigView) -> String {
    let mut text = String::from("xPST - Platform Health Check\n\n");
    text.push_str("Testing connectivity to all platforms (no uploads)...\n\n");

    let network = payload.get("network").cloned().unwrap_or(Value::Null);
    if network.get("online").and_then(Value::as_bool) == Some(false) {
        let detail = network
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or_default();
        text.push_str(&format!(
            "⚠️  OFFLINE: {detail}\n\
             xPST is running from local state; every platform check below is limited until \
             connectivity returns.\n\n"
        ));
    }

    // ── Stored sessions ──
    text.push_str("Stored Sessions:\n");
    if let Some(sessions) = payload.get("sessions").and_then(Value::as_object) {
        for (name, info) in sessions {
            let present = info
                .get("present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !present {
                text.push_str(&format!("  ⚪ {}: no stored session\n", title_case(name)));
                continue;
            }
            let age = info.get("age_days").and_then(Value::as_i64);
            let flag = if age.is_some_and(|age| age > 30) {
                "⚠️"
            } else {
                "✅"
            };
            let age_text =
                age.map_or_else(|| "age unknown".to_string(), |age| format!("{age}d old"));
            text.push_str(&format!(
                "  {flag} {}: session file present ({age_text})\n",
                title_case(name)
            ));
            if let Some(age) = age.filter(|age| *age > 30) {
                text.push_str(&format!(
                    "     Session is {age} days old — platforms commonly expire or challenge \
                     these; re-auth with `xpst connect {name}`\n"
                ));
            }
        }
    }
    text.push('\n');

    // ── Sources ──
    text.push_str("TikTok Source:\n");
    if let Some(sources) = payload.get("sources").and_then(Value::as_object) {
        for (source_name, source_health) in sources {
            let status_ok = source_health.get("status").and_then(Value::as_str) == Some("ok");
            let icon = if status_ok { "✅" } else { "❌" };
            text.push_str(&format!("  {icon} {}\n", title_case(source_name)));
            if let Some(version) = source_health.get("yt_dlp_version").and_then(Value::as_str) {
                text.push_str(&format!("     yt-dlp version: {version}\n"));
            }
            if let Some(path) = source_health.get("yt_dlp_path").and_then(Value::as_str) {
                text.push_str(&format!("     yt-dlp path: {path}\n"));
            }
            if let Some(username) = source_health.get("username").and_then(Value::as_str) {
                if !username.is_empty() {
                    text.push_str(&format!("     Username: @{username}\n"));
                }
            }
            if source_health
                .get("cookies_available")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                text.push_str("     Cookies: available\n");
            }
            if !status_ok {
                if let Some(error) = source_health.get("error").and_then(Value::as_str) {
                    text.push_str(&format!("     Error: {error}\n"));
                }
            }
        }
    }

    // ── Platforms ──
    text.push_str("\nPlatforms:\n");
    let mut all_ok = true;
    let mut any_platform = false;
    if let Some(platforms) = payload.get("platforms").and_then(Value::as_object) {
        for (platform_name, platform_health) in platforms {
            any_platform = true;
            let authenticated = platform_health
                .get("authenticated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let session_valid = platform_health
                .get("session_valid")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let source_only = platform_health
                .get("source_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let (icon, status_text) = if source_only {
                ("ℹ️", "Source only — not a posting destination")
            } else if authenticated && session_valid {
                ("✅", "Connected")
            } else if authenticated {
                all_ok = false;
                ("⚠️", "Session may be expired")
            } else {
                all_ok = false;
                ("❌", "Not authenticated")
            };
            let role = platform_health.get("posting_role").and_then(Value::as_str);
            text.push_str(&format!(
                "  {icon} {}: {status_text}{}\n",
                title_case(platform_name),
                role.map_or_else(String::new, |role| format!(" (role: {role})"))
            ));

            if let Some(details) = platform_health.get("details").and_then(Value::as_object) {
                if let Some(channel) = details.get("channel_name").and_then(Value::as_str) {
                    text.push_str(&format!("     Channel: {channel}\n"));
                }
                if let Some(username) = details.get("username").and_then(Value::as_str) {
                    text.push_str(&format!("     Username: @{username}\n"));
                }
                if let Some(full_name) = details.get("full_name").and_then(Value::as_str) {
                    text.push_str(&format!("     Name: {full_name}\n"));
                }
            }
            if source_only {
                if let Some(note) = platform_health.get("posting_note").and_then(Value::as_str) {
                    if platform_health.get("error").is_none_or(Value::is_null) {
                        text.push_str(&format!("     {note}\n"));
                    }
                }
            }
            if let Some(error) = platform_health.get("error").and_then(Value::as_str) {
                text.push_str(&format!("     Error: {error}\n"));
            }
        }
    }

    // ── Circuit breakers ──
    if let Some(breakers) = payload.get("circuit_breakers").and_then(Value::as_object) {
        if !breakers.is_empty() {
            text.push_str("\nCircuit Breakers:\n");
            for (name, data) in breakers {
                let state = data
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let failures = data
                    .get("failure_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                match state {
                    "open" => text.push_str(&format!(
                        "  🔴 {}: OPEN ({failures} failures)\n",
                        title_case(name)
                    )),
                    "half_open" => {
                        text.push_str(&format!("  🟡 {}: HALF-OPEN (testing)\n", title_case(name)))
                    }
                    _ => text.push_str(&format!("  🟢 {}: CLOSED (healthy)\n", title_case(name))),
                }
            }
        }
    }

    // ── Rate-limit cooldowns ──
    let cooldowns = payload
        .get("rate_limit_cooldowns")
        .cloned()
        .unwrap_or(Value::Null);
    let cooling = cooldowns
        .get("active")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    text.push_str("\nRate-limit Cooldowns:\n");
    if cooling.is_empty() {
        text.push_str("  🟢 none active\n");
    } else {
        for entry in &cooling {
            let platform = entry.as_str().unwrap_or_default();
            let record = cooldowns
                .get("cooldowns")
                .and_then(|map| map.get(platform))
                .cloned()
                .unwrap_or(Value::Null);
            let remaining = record
                .get("remaining_human")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let strikes = record
                .get("strikes")
                .map_or_else(|| "?".to_string(), |value| value.to_string());
            let until = record
                .get("until_display")
                .and_then(Value::as_str)
                .map_or_else(String::new, |until| format!(", until {until}"));
            text.push_str(&format!(
                "  ⏳ {}: {remaining} remaining (strike {strikes}{until})\n",
                title_case(platform)
            ));
            if let Some(reason) = record.get("last_reason").and_then(Value::as_str) {
                text.push_str(&format!("     {reason}\n"));
            }
        }
        if let Some(note) = cooldowns.get("note").and_then(Value::as_str) {
            text.push_str(&format!("  {note}\n"));
        }
    }

    // ── Quotas ──
    if let Some(quotas) = payload.get("quotas").and_then(Value::as_object) {
        if !quotas.is_empty() {
            text.push_str("\nAPI Quotas:\n");
            for (name, info) in quotas {
                let remaining = info
                    .get("remaining")
                    .map_or_else(|| "?".to_string(), |value| value.to_string());
                let daily = info
                    .get("daily_limit")
                    .map_or_else(|| "?".to_string(), |value| value.to_string());
                text.push_str(&format!(
                    "  {}: {remaining}/{daily} uploads remaining today\n",
                    title_case(name)
                ));
            }
        }
    }

    // ── Notifications ──
    //
    // `src/xpst/cli.py:2493-2503`: enabled prints the targets it would reach,
    // disabled prints one dim line. The targets are the two configured
    // endpoints, in Discord-then-Telegram order, and `no targets` when neither
    // is set — the shipped sentence, not a guess.
    //
    // Every test here is Python TRUTHINESS, not a type check: the shipped
    // command reads `config.notifications.enabled` (a dataclass field the file
    // merge assigns verbatim, so `enabled: "yes"` or `enabled: 1` is truthy)
    // and then `if config.notifications.discord_webhook_url:` — a non-empty
    // string, or any non-zero number, names the target. `as_bool`/`as_str`
    // would answer `disabled` / `no targets` for both, which is a different
    // sentence from the shipped engine's.
    let notifications = view.section("notifications");
    let enabled = notifications
        .and_then(|section| section.get("enabled"))
        .is_some_and(xpst_surface::config_view::truthy);
    if enabled {
        let mut targets: Vec<&str> = Vec::new();
        if notifications
            .and_then(|section| section.get("discord"))
            .and_then(xpst_config::Value::as_mapping)
            .and_then(|block| block.get("webhook_url"))
            .is_some_and(xpst_surface::config_view::truthy)
        {
            targets.push("Discord");
        }
        if notifications
            .and_then(|section| section.get("telegram"))
            .and_then(xpst_config::Value::as_mapping)
            .and_then(|block| block.get("bot_token"))
            .is_some_and(xpst_surface::config_view::truthy)
        {
            targets.push("Telegram");
        }
        let targets = if targets.is_empty() {
            "no targets".to_string()
        } else {
            targets.join(", ")
        };
        text.push_str(&format!("\nNotifications:\n  ✅ Enabled ({targets})\n"));
    } else {
        text.push_str("\nNotifications: disabled\n");
    }

    // ── Summary ──
    text.push('\n');
    if all_ok && any_platform {
        text.push_str("✅ All platforms healthy!\n");
    } else if !any_platform {
        text.push_str("⚠️ No platforms configured\n");
    } else {
        text.push_str("⚠️ Some platforms need attention\n");
    }
    text
}

/// `str.title()` for the platform names the payload carries.
fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = true;
    for character in text.chars() {
        if character.is_alphanumeric() {
            if start {
                out.extend(character.to_uppercase());
                start = false;
            } else {
                out.extend(character.to_lowercase());
            }
        } else {
            out.push(character);
            start = true;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A view with the given `config.yaml` body, resolved the way `run` does.
    fn view_for(config: &str) -> (ConfigView, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "xpst-health-text-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        std::fs::write(&path, config).unwrap();
        let document = xpst_config::ConfigDocument::read(&path)
            .expect("config parses")
            .raw()
            .clone();
        let view = ConfigView::load(&document, &dir, &|name| std::env::var(name).ok())
            .expect("config view");
        (view, dir)
    }

    #[test]
    fn title_case_matches_pythons_str_title() {
        assert_eq!(title_case("youtube"), "Youtube");
        assert_eq!(title_case("x"), "X");
        assert_eq!(title_case("rate_limit"), "Rate_Limit");
    }

    #[test]
    fn an_offline_payload_leads_with_the_offline_banner() {
        let payload = serde_json::json!({
            "network": {"online": false, "detail": "offline — nothing", "error": "nothing"},
            "sessions": {},
            "sources": {},
            "platforms": {},
            "circuit_breakers": {},
            "rate_limit_cooldowns": {"active": [], "cooldowns": {}, "note": "n"},
            "quotas": {},
        });
        let (view, dir) = view_for("version: 4\n");
        let text = render_text(&payload, &view);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.contains("⚠️  OFFLINE: offline — nothing"), "{text}");
        assert!(text.contains("⚠️ No platforms configured"), "{text}");
    }

    /// The `Notifications:` line is a section, not a footnote: Python prints it
    /// between `API Quotas` and the summary, and a disabled profile says so.
    #[test]
    fn text_mode_renders_the_notifications_section_in_pythons_order() {
        let (view, dir) = view_for("version: 4\n");
        let payload = serde_json::json!({
            "network": {"online": true, "detail": "online", "error": null},
            "sessions": {},
            "sources": {},
            "platforms": {},
            "circuit_breakers": {},
            "rate_limit_cooldowns": {"active": [], "cooldowns": {}, "note": "n"},
            "quotas": {"youtube": {"remaining": 5, "daily_limit": 5}},
        });
        let text = render_text(&payload, &view);
        let _ = std::fs::remove_dir_all(&dir);
        let quotas = text.find("API Quotas:").expect("quotas section");
        let notifications = text.find("Notifications:").expect("notifications section");
        let summary = text.find("⚠️ No platforms configured").expect("summary");
        assert!(
            quotas < notifications && notifications < summary,
            "Notifications must sit between API Quotas and the summary:\n{text}"
        );
        assert!(text.contains("\nNotifications: disabled\n"), "{text}");
    }

    /// An enabled profile names the endpoints it would reach, in Python's order.
    #[test]
    fn text_mode_names_the_enabled_notification_targets() {
        let (view, dir) = view_for(
            "version: 4\nnotifications:\n  enabled: true\n  discord:\n    webhook_url: https://discord.example/hook\n  telegram:\n    bot_token: 123:abc\n",
        );
        let payload = serde_json::json!({
            "network": {"online": true, "detail": "online", "error": null},
            "sessions": {},
            "sources": {},
            "platforms": {},
            "circuit_breakers": {},
            "rate_limit_cooldowns": {"active": [], "cooldowns": {}, "note": "n"},
            "quotas": {},
        });
        let text = render_text(&payload, &view);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            text.contains("\nNotifications:\n  ✅ Enabled (Discord, Telegram)\n"),
            "{text}"
        );
    }

    /// Enabled with no endpoint configured is `no targets`, not an empty pair.
    #[test]
    fn text_mode_says_no_targets_when_none_is_configured() {
        let (view, dir) = view_for("version: 4\nnotifications:\n  enabled: true\n");
        let payload = serde_json::json!({
            "network": {"online": true, "detail": "online", "error": null},
            "sessions": {},
            "sources": {},
            "platforms": {},
            "circuit_breakers": {},
            "rate_limit_cooldowns": {"active": [], "cooldowns": {}, "note": "n"},
            "quotas": {},
        });
        let text = render_text(&payload, &view);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            text.contains("\nNotifications:\n  ✅ Enabled (no targets)\n"),
            "{text}"
        );
    }

    /// `enabled` is read for TRUTHINESS, not for `bool`.
    ///
    /// `_merge_config` assigns `notif.get("enabled", …)` straight onto the
    /// dataclass field, so a quoted `"yes"`, a `1` or a `"false"` all reach
    /// `if config.notifications.enabled:` as themselves. Python answers
    /// `Enabled` for the first two and `Enabled` for `"false"` as well (a
    /// non-empty string is truthy) — verified against the shipped engine under
    /// a TTY. A `as_bool()` read answers `disabled` for every one of them.
    #[test]
    fn text_mode_reads_enabled_for_truthiness_like_python() {
        for (value, expected) in [
            ("\"yes\"", "Enabled"),
            ("1", "Enabled"),
            ("\"false\"", "Enabled"),
            ("0", "disabled"),
            ("null", "disabled"),
        ] {
            let (view, dir) =
                view_for(&format!("version: 4\nnotifications:\n  enabled: {value}\n"));
            let payload = serde_json::json!({
                "network": {"online": true, "detail": "online", "error": null},
                "sessions": {},
                "sources": {},
                "platforms": {},
                "circuit_breakers": {},
                "rate_limit_cooldowns": {"active": [], "cooldowns": {}, "note": "n"},
                "quotas": {},
            });
            let text = render_text(&payload, &view);
            let _ = std::fs::remove_dir_all(&dir);
            // Enabled is a two-line block (`Notifications:` then the targets);
            // disabled is the one-line sentence.
            let rendered = if expected == "Enabled" {
                text.contains("\nNotifications:\n  ✅ Enabled (no targets)\n")
            } else {
                text.contains("\nNotifications: disabled\n")
            };
            assert!(
                rendered,
                "enabled: {value} must render `{expected}`:\n{text}"
            );
        }
    }

    /// The endpoint tests are truthiness too: a numeric webhook or token is a
    /// configured target in Python (`if config.notifications.discord_webhook_url:`),
    /// and an empty string is not.
    #[test]
    fn text_mode_reads_the_endpoints_for_truthiness_like_python() {
        let (view, dir) = view_for(
            "version: 4\nnotifications:\n  enabled: true\n  discord:\n    webhook_url: 12345\n  telegram:\n    bot_token: 999\n",
        );
        let payload = serde_json::json!({
            "network": {"online": true, "detail": "online", "error": null},
            "sessions": {},
            "sources": {},
            "platforms": {},
            "circuit_breakers": {},
            "rate_limit_cooldowns": {"active": [], "cooldowns": {}, "note": "n"},
            "quotas": {},
        });
        let text = render_text(&payload, &view);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            text.contains("\nNotifications:\n  ✅ Enabled (Discord, Telegram)\n"),
            "a numeric endpoint is a configured target in Python:\n{text}"
        );
    }
}
