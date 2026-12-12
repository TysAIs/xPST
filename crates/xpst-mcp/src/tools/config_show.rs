//! `xpst_config_show` — the configuration with secrets masked.
//!
//! Mirrors `_handle_config_show()`: seven account sections plus `video`,
//! `monitoring` and `schedule`, each rendered as `dict(section.__dict__)` — the
//! **whole model**, defaults included — with secrets masked by
//! `_mask_sensitive_values()` and nested dataclasses rendered as `repr()`
//! strings (`EncodingConfig(resolution=1920, ...)`).
//!
//! The defaults are not hand-written here. `tests/fixtures/python_config_show_model.json`
//! is captured from the shipped model by `scripts/capture_mcp_tool_registry.py`
//! (nested dicts, field order preserved, plus the class name of every nested
//! dataclass), and the operator's `config.yaml` is merged onto it field by
//! field. That is what makes a defaulted field visible to an agent: a
//! file-only projection would report `accounts.youtube.enabled` as absent when
//! the engine actually runs with `true`.
//!
//! A missing `config.yaml` is not an error — `XPSTConfig.load()` materializes
//! the defaults, so the tool answers the defaults.

use serde_json::{Map, Value};

use crate::error::ToolError;

use super::ToolContext;

/// Captured from the shipped model; regenerate, never edit by hand.
const MODEL: &str = xpst_config::PYTHON_CONFIG_MODEL;

/// The sections `_handle_config_show()` projects, in its order.
const SECTIONS: &[&str] = &["accounts", "video", "monitoring", "schedule"];

pub fn run(ctx: &ToolContext, _arguments: &Value) -> Result<Value, ToolError> {
    let document: Value = serde_json::from_str(MODEL).map_err(|err| ToolError::Malformed {
        kind: "config projection fixture",
        path: "crates/xpst-config/src/resources/python_config_model.json".to_string(),
        detail: err.to_string(),
    })?;
    let model = document.get("model").cloned().unwrap_or(Value::Null);
    let classes = document
        .get("repr_classes")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let defaults = document
        .get("repr_defaults")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    let file = read_config(ctx)?;
    let mut projection =
        xpst_config::project_config_model(&model, file.as_ref(), &classes, &defaults);
    // The captured model carries every section (the `diagnostics` snapshot
    // reads `reliability`, `notifications` and `rate_limits` too); this tool
    // serves the four `_handle_config_show()` projects.
    if let Some(map) = projection.as_object_mut() {
        map.retain(|key, _| SECTIONS.contains(&key.as_str()));
    }
    // Reprs first, then masking: Python's `_mask_sensitive_values()` walks
    // dicts and lists only, so a nested dataclass is rendered by `repr()` with
    // its values intact (`TikTokAggregatorConfig(api_key_ref='zernio_api_key',
    // ...)`). Masking first would blank a field Python leaves visible.
    render_reprs(&mut projection, &classes);
    mask(&mut projection);
    // `XPSTConfig.load()` rebases a shipped `~/.xpst/...` path onto the active
    // profile before `_expand_paths` runs, so the document an agent reads
    // carries the profile's own paths — including `monitoring.log_file`, which
    // is the file `setup_logging()` opens. Without this the projection reports
    // the operator's real log path to a sandboxed run.
    rebase_profile_paths(&mut projection, ctx.paths.config_dir());
    xpst_config::expand_config_paths(&mut projection);
    Ok(projection)
}

/// `_rebase_credential_paths`, for the fields this projection carries.
///
/// The five credential fields live under `accounts.<platform>.<field>`; the
/// log file and the download directory are top-level section fields. All are
/// shipped `~/.xpst` defaults, so all belong to the profile when
/// `XPST_CONFIG_DIR` selects one (Python's `_REBASABLE_PATH_FIELDS`).
fn rebase_profile_paths(projection: &mut Value, config_dir: &std::path::Path) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let default_root = std::path::PathBuf::from(home).join(".xpst");
    if config_dir == default_root {
        return;
    }
    let mut fields: Vec<(&str, &str, bool)> = xpst_config::REBASABLE_CREDENTIAL_FIELDS
        .iter()
        .map(|(section, field)| (*section, *field, true))
        .collect();
    fields.push(("monitoring", "log_file", false));
    fields.push(("video", "download_dir", false));
    for (section, field, nested) in fields {
        let path: &[&str] = if nested {
            &["accounts", section, field]
        } else {
            &[section, field]
        };
        let Some(target) = navigate_mut(projection, path) else {
            continue;
        };
        let Value::String(raw) = target else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let candidate = std::path::PathBuf::from(xpst_config::expand_home(raw));
        let Ok(relative) = candidate.strip_prefix(&default_root) else {
            continue;
        };
        *target = Value::String(config_dir.join(relative).display().to_string());
    }
}

/// The operator's `config.yaml`, or `None` when the profile has never been used.
fn read_config(ctx: &ToolContext) -> Result<Option<Value>, ToolError> {
    let path = ctx.paths.config_file();
    let path_text = path.display().to_string();
    match xpst_config::ConfigDocument::read(&path) {
        Ok(document) => serde_json::to_value(document.raw())
            .map(Some)
            .map_err(|err| ToolError::Malformed {
                kind: "config file",
                path: path_text,
                detail: err.to_string(),
            }),
        Err(xpst_config::ConfigError::NotFound { .. }) => Ok(None),
        Err(err) => Err(ToolError::Malformed {
            kind: "config file",
            path: path_text,
            detail: err.to_string(),
        }),
    }
}

/// `_mask_sensitive_values()`: a key containing a sensitive keyword whose value
/// is a non-empty string becomes `***`. Empty strings stay empty so "not
/// configured" remains visible.
fn mask(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                let lower = key.to_lowercase();
                let sensitive = xpst_config::SENSITIVE_KEYWORDS
                    .iter()
                    .any(|keyword| lower.contains(keyword));
                match child {
                    Value::String(text) if sensitive && !text.is_empty() => {
                        *text = "***".to_string();
                    }
                    other => mask(other),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask),
        _ => {}
    }
}

/// Replace every nested dataclass with Python's `repr()` of it.
///
/// `repr_classes` names the paths (`video.encoding_youtube`,
/// `accounts.tiktok.aggregator`); the section roots stay objects because Python
/// renders them with `dict(section.__dict__)`.
fn render_reprs(projection: &mut Value, classes: &Value) {
    let Some(classes) = classes.as_object() else {
        return;
    };
    for (path, class) in classes {
        let Some(class) = class.as_str() else {
            continue;
        };
        let segments: Vec<&str> = path.split('.').collect();
        if segments.len() < 2 {
            continue;
        }
        // `accounts.<platform>` is a section root: Python renders it with
        // `dict(section.__dict__)`, so it stays an object.
        if segments.len() == 2 && segments[0] == "accounts" {
            continue;
        }
        let Some(target) = navigate_mut(projection, &segments) else {
            continue;
        };
        if target.is_object() {
            *target = Value::String(format!("{class}({})", repr_fields(target)));
        }
    }
}

fn navigate_mut<'a>(root: &'a mut Value, segments: &[&str]) -> Option<&'a mut Value> {
    let mut current = root;
    for segment in segments {
        current = current.as_object_mut()?.get_mut(*segment)?;
    }
    Some(current)
}

/// `field=value, field=value` in the model's field order.
fn repr_fields(object: &Value) -> String {
    let Some(map) = object.as_object() else {
        return String::new();
    };
    map.iter()
        .map(|(key, value)| format!("{key}={}", python_repr(value)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Python's `repr()` for the scalar and collection values these dataclasses
/// hold: `None`, `True`/`False`, numbers, single-quoted strings, and the two
/// collection forms.
fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_str_repr(text),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(python_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, item)| format!("{}: {}", python_str_repr(key), python_repr(item)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Python's `repr()` for a string: single quotes unless the value contains one
/// and no double quote, with backslashes and the quote escaped.
fn python_str_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_captured_model_carries_every_section_python_serves() {
        let document: Value = serde_json::from_str(MODEL).expect("fixture parses");
        let model = &document["model"];
        // The section SET, not the order: `serde_json` renders a sorted map now
        // that the byte-parity harness and its `preserve_order` feature are gone
        // (M0.2), so the capture's key order is no longer the contract.
        let mut sections: Vec<String> = model
            .as_object()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        sections.sort();
        assert_eq!(
            sections,
            vec![
                "accounts".to_string(),
                "monitoring".to_string(),
                "notifications".to_string(),
                "rate_limits".to_string(),
                "reliability".to_string(),
                "schedule".to_string(),
                "video".to_string()
            ]
        );
        let accounts = model["accounts"].as_object().expect("accounts");
        let mut platforms: Vec<String> = accounts.keys().cloned().collect();
        platforms.sort();
        assert_eq!(
            platforms,
            vec![
                "instagram".to_string(),
                "local".to_string(),
                "messenger".to_string(),
                "threads".to_string(),
                "tiktok".to_string(),
                "x".to_string(),
                "youtube".to_string()
            ]
        );
        assert_eq!(
            document["repr_classes"]["video.encoding_youtube"],
            "EncodingConfig"
        );
        assert_eq!(
            document["repr_classes"]["accounts.tiktok.aggregator"],
            "TikTokAggregatorConfig"
        );
    }

    #[test]
    fn repr_matches_pythons_for_the_values_these_dataclasses_hold() {
        assert_eq!(python_repr(&Value::Null), "None");
        assert_eq!(python_repr(&Value::Bool(true)), "True");
        assert_eq!(python_repr(&serde_json::json!(1920)), "1920");
        assert_eq!(python_repr(&serde_json::json!("8M")), "'8M'");
        assert_eq!(python_repr(&serde_json::json!(["a", "b"])), "['a', 'b']");
        assert_eq!(python_repr(&serde_json::json!({"k": 1})), "{'k': 1}");
        // A value containing a single quote is double-quoted, like Python.
        assert_eq!(python_repr(&serde_json::json!("it's")), "\"it's\"");
    }

    #[test]
    fn the_file_overrides_the_model_field_by_field() {
        let model = serde_json::json!({
            "accounts": {"youtube": {"enabled": true, "username": ""}},
            "video": {"download_dir": "~/.xpst/downloads", "encoding_youtube": {"resolution": 1920, "fps": 60}},
            "monitoring": {"log_level": "INFO"},
            "schedule": {"check_interval": 300}
        });
        let classes = serde_json::json!({
            "accounts.youtube": "YouTubeAccountConfig",
            "video": "VideoConfig",
            "video.encoding_youtube": "EncodingConfig"
        });
        let defaults = serde_json::json!({
            "video.encoding_youtube": {"resolution": null, "fps": null, "color": "bt709"}
        });
        let file = serde_json::json!({
            "accounts": {"youtube": {"username": "alice"}},
            "video": {"encoding": {"youtube": {"resolution": 1080}}},
            "monitoring": {"log_level": "DEBUG"}
        });
        let projection =
            xpst_config::project_config_model(&model, Some(&file), &classes, &defaults);
        assert_eq!(projection["accounts"]["youtube"]["enabled"], true);
        assert_eq!(projection["accounts"]["youtube"]["username"], "alice");
        // A partial encoding block is `EncodingConfig(**block)`: the fields it
        // omits fall back to the *dataclass* defaults, not to the shipped
        // youtube preset (`fps: 60` in the model).
        assert_eq!(projection["video"]["encoding_youtube"]["resolution"], 1080);
        assert_eq!(projection["video"]["encoding_youtube"]["fps"], Value::Null);
        assert_eq!(projection["video"]["encoding_youtube"]["color"], "bt709");
        assert_eq!(projection["monitoring"]["log_level"], "DEBUG");
        assert_eq!(projection["schedule"]["check_interval"], 300);
    }

    #[test]
    fn masking_keeps_empty_strings_and_masks_non_empty_secrets() {
        let mut value = serde_json::json!({
            "client_secret": "abc",
            "client_key": "",
            "auth_mode": "cookies",
            "nested": {"session_file": "/tmp/x"}
        });
        mask(&mut value);
        assert_eq!(value["client_secret"], "***");
        assert_eq!(value["client_key"], "");
        assert_eq!(value["auth_mode"], "***");
        assert_eq!(value["nested"]["session_file"], "***");
    }

    /// The projection must report the PROFILE's log file, not the operator's.
    ///
    /// `XPSTConfig.load()` rebases a shipped `~/.xpst/...` path onto the active
    /// config directory, and `monitoring.log_file` is the file
    /// `setup_logging()` opens — so a sandboxed run that read the un-rebased
    /// default would be told to write the operator's real log. Measured
    /// 2026-12-08: a full pytest run appended ~1.2 MB to it. The download
    /// directory is the same defect one step further out: `repair_local_setup`
    /// creates it, so a sandboxed first run created the operator's real
    /// `~/.xpst/downloads`.
    #[test]
    fn a_profile_rebases_the_log_file_the_download_dir_and_the_credentials() {
        let mut value = serde_json::json!({
            "accounts": {
                "youtube": {"token_file": "~/.xpst/credentials/youtube_token.json"},
                "x": {"cookies_file": "/srv/creds/x.json"}
            },
            "video": {"download_dir": "~/.xpst/downloads"},
            "monitoring": {"log_file": "~/.xpst/logs/xpst.log"}
        });
        rebase_profile_paths(&mut value, std::path::Path::new("/tmp/profile"));
        assert_eq!(
            value["monitoring"]["log_file"],
            "/tmp/profile/logs/xpst.log"
        );
        assert_eq!(
            value["accounts"]["youtube"]["token_file"],
            "/tmp/profile/credentials/youtube_token.json"
        );
        assert_eq!(value["video"]["download_dir"], "/tmp/profile/downloads");
        // A deliberate path is never moved.
        assert_eq!(value["accounts"]["x"]["cookies_file"], "/srv/creds/x.json");
    }

    /// No `XPST_CONFIG_DIR` profile means no rebase: the default install keeps
    /// `~/.xpst/...` exactly as the model captured it.
    #[test]
    fn the_default_profile_is_not_rebased() {
        let home = std::env::var("HOME").expect("HOME");
        let mut value = serde_json::json!({
            "monitoring": {"log_file": "~/.xpst/logs/xpst.log"}
        });
        rebase_profile_paths(&mut value, std::path::Path::new(&format!("{home}/.xpst")));
        assert_eq!(value["monitoring"]["log_file"], "~/.xpst/logs/xpst.log");
    }
}
