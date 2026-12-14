//! `xpst quota` — the per-platform upload allowance.
//!
//! Parity target: `src/xpst/cli.py::quota` → `QuotaManager.get_detailed_status`.
//! The ledger, the config convergence and the YouTube bucket block live in
//! [`xpst_surface::quota`] because `xpst health` and `xpst doctor` read the same
//! document and `xpst-mcp` cannot depend on this crate. This module is the
//! command's own projection: the detailed per-platform rows plus the text
//! renderer.
//!
//! **Divergences, recorded in the parity ledger, removed in M0.2:** text mode renders a plain table
//! instead of Rich's box table (`--json` is the parity surface), and a
//! `last_reset` that is not ISO-8601 is treated as "no reset" where Python
//! raises `ValueError`.

use std::io::Write;

use clap::ArgMatches;
use xpst_config::Value;

pub use xpst_surface::quota::{
    youtube_units, PlatformQuota, Quotas, CONFIG_LIMITED, X_MONTHLY_LIMIT, YOUTUBE_CEILING,
    YOUTUBE_COST_PER_CALL, YOUTUBE_DEFAULT_CAP, YOUTUBE_OTHER_ENDPOINTS, YOUTUBE_SOURCE,
};

use crate::commands::config_view;
use crate::output::{integer, null, object, string, write_python_json, write_text};
use crate::{exit, flag, GlobalOptions};

/// Run `quota`.
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let dir = view.config_dir().to_path_buf();

    let mut quotas = Quotas::load(&dir);
    if quotas.apply_config_limits(&view) {
        if let Err(error) = quotas.save(&dir) {
            let _ = writeln!(err, "xpst quota: cannot write the usage ledger: {error}");
            return exit::GENERAL;
        }
    }

    let now = jiff::ZonedDateTime::now();
    let mut payload = Vec::new();
    for row in &mut quotas.rows {
        row.check_reset(&now);
        let remaining = row.remaining_today(&now);
        let mut entries = vec![
            ("daily_limit", integer(row.daily_limit)),
            ("used_today", integer(row.used_today)),
            ("remaining", remaining.map_or_else(null, integer)),
            ("hourly_limit", row.hourly_limit.map_or_else(null, integer)),
            ("used_this_hour", integer(row.used_this_hour)),
        ];
        if row.platform == "youtube" {
            entries.push((
                "quota_units",
                youtube_units(row.used_today, row.daily_limit),
            ));
        }
        if row.platform == "instagram" {
            entries.push((
                "auth_mode",
                string(view.python_text("instagram", "auth_mode")),
            ));
        }
        if row.platform == "x" {
            entries.push(("auth_mode", string(view.python_text("x", "auth_mode"))));
        }
        payload.push((row.platform.clone(), object(entries)));
    }

    if json {
        let mut map = xpst_config::Mapping::new();
        for (name, value) in payload {
            map.insert(Value::String(name), value);
        }
        let _ = write_python_json(out, &Value::Mapping(map));
        return exit::SUCCESS;
    }

    let mut text = String::from("API Quota Status\n");
    for (name, value) in &payload {
        let remaining = match value.get("remaining") {
            Some(Value::Null) | None => "unlimited".to_string(),
            Some(other) => xpst_config::python_style_json(other).unwrap_or_default(),
        };
        text.push_str(&format!(
            "  {:<10} used {} of {} ({} remaining)\n",
            name,
            xpst_config::python_style_json(value.get("used_today").unwrap_or(&Value::Null))
                .unwrap_or_default(),
            xpst_config::python_style_json(value.get("daily_limit").unwrap_or(&Value::Null))
                .unwrap_or_default(),
            remaining,
        ));
    }
    text.push_str(&format!(
        "\nYouTube uploads: {}/{} calls used today in the videos.insert bucket\n",
        quotas
            .rows
            .iter()
            .find(|row| row.platform == "youtube")
            .map_or(0, |row| row.used_today),
        YOUTUBE_CEILING
    ));
    text.push_str(&format!(
        "Other YouTube Data API endpoints share {YOUTUBE_OTHER_ENDPOINTS} units/day.\n"
    ));
    text.push_str(&format!(
        "X Free tier: {X_MONTHLY_LIMIT} posts/month limit\n"
    ));
    let _ = write_text(out, &text);
    exit::SUCCESS
}
