//! The request both surfaces build, and the argument rules that build it.
//!
//! Parity targets: `src/xpst/cli.py::post` (the argument half) and
//! `src/xpst/mcp/server.py::_handle_post` (the argument half).
//!
//! The two surfaces do **not** accept the same arguments, and this module keeps
//! that difference instead of reconciling it:
//!
//! * the CLI takes `--video` (repeatable), `--caption`, `--caption-for`,
//!   `--text`, `--content-type`, `--platforms`, `--all`, `--visibility`,
//!   `--shorts`/`--long`, `--dry-run` and `--now`, and refuses a malformed
//!   invocation with Click's usage error (exit 2);
//! * the MCP tool takes `video_path` + `carousel_paths`, `caption`, `text`,
//!   `content_type`, `overrides`, `platforms`, `all`, `visibility`, `dry_run`
//!   and `force`, and answers a *payload* for a request with nothing to post
//!   (`{ok: false, blockers: [...]}`) rather than a usage error.
//!
//! What they share is the request itself: media paths, one body, the stated
//! content type, the destination request, the per-destination copy and the
//! visibility. Everything downstream reads this value, so the two surfaces cannot
//! disagree about what was asked for.

use std::collections::BTreeMap;

use serde_json::Value;

use xpst_core::content::ContentContractError;
use xpst_surface::content_request::DestinationOverride;

/// A usage error, rendered the way Click renders one.
///
/// The CLI prints `Usage: … / Try '… --help' for help. / Error: <message>` and
/// exits 2. The message is the `click.UsageError` text, verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError {
    pub message: String,
}

impl UsageError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The CLI's parsed arguments, one field per Click parameter.
///
/// A struct rather than eleven positional parameters: the shipped `post` takes
/// eleven options, and a positional call site is one reordering away from
/// posting the caption as the visibility.
#[derive(Debug, Clone, Default)]
pub struct CliArguments {
    pub video: Vec<String>,
    pub caption: Option<String>,
    pub caption_for: Vec<String>,
    pub text: Option<String>,
    pub content_type: Option<String>,
    pub platforms: Option<String>,
    pub all_connected: bool,
    pub visibility: Option<String>,
    pub shorts: bool,
    pub long_form: bool,
    pub now: bool,
}

/// One publish request, as both surfaces build it.
#[derive(Debug, Clone, Default)]
pub struct PostRequest {
    /// The media files, in request order (`--video` repeated, or
    /// `video_path` + `carousel_paths`).
    pub media_paths: Vec<String>,
    /// The shared body: `--text` when given, else `--caption` (CLI), or
    /// `text or caption` (MCP).
    pub body: String,
    /// The stated content type, or `None` when the caller stated none.
    pub content_type: Option<String>,
    /// The explicit destination request (`--platforms`), or `None`.
    pub platforms: Option<Vec<String>>,
    /// `--all` / `"all": true`.
    pub all_connected: bool,
    /// The requested upload-time visibility, or `None` for "nothing requested".
    ///
    /// **No default.** `None` keeps TikTok's reactive downgrade; defaulting it
    /// to `"public"` would be a stricter request that refuses where Python
    /// publishes (design risk #8).
    pub visibility: Option<String>,
    /// `--shorts` / `--long`, as the canonical mode string.
    pub video_mode: Option<String>,
    /// `--caption-for PLATFORM=TEXT`, keyed by the lower-cased platform.
    pub caption_for: BTreeMap<String, DestinationOverride>,
    /// `--now` / `"force": true`: publish even outside the posting window.
    pub now: bool,
    /// The `state.json` key this publish records under, when the caller already
    /// knows it.
    ///
    /// A batch command does: the shipped engine keys `posted_videos` by the
    /// SOURCE's own `video_id` (`111`, `clip1`), so `run`/`watch`/`backfill`
    /// must record under that id or the next cycle's `filter_new` asks about a
    /// key nothing ever writes and re-publishes the same video forever.
    /// `None` keeps the manual-post rule (`<stem>-<content_hash[:8]>`), which is
    /// what `post` and `xpst_post` use.
    pub record_id: Option<String>,
    /// The `source_platform` the record this publish creates carries.
    ///
    /// The shipped engine passes the source it fetched from
    /// (`_process_video(video, source)` → `upload_to_platform(source_platform=
    /// source)`), so a `run` record says `tiktok`; a manual post (`post`,
    /// `xpst_post`, `backfill`, `failures retry`) says `local`. `backfill`'s
    /// source filter reads this field, so a record that always said `local` was
    /// invisible to `xpst_backfill {"source": "tiktok"}`.
    ///
    /// `None` means "derive it from `record_id`" — the composite
    /// `source:video_id` a bidirectional post keys on carries its source in the
    /// prefix, and a manual post has no source at all.
    pub source_platform: Option<String>,
}

impl PostRequest {
    /// The CLI's argument rules, in Python's order.
    ///
    /// Every refusal here is a `click.UsageError` in the shipped engine, so the
    /// caller renders it as a usage error and exits 2. The order matters: a
    /// request that trips two rules reports the first one Python reports.
    pub fn from_cli(arguments: CliArguments) -> Result<Self, UsageError> {
        let CliArguments {
            video,
            caption,
            caption_for,
            text,
            content_type,
            platforms,
            all_connected,
            visibility,
            shorts,
            long_form,
            now,
        } = arguments;
        if shorts && long_form {
            return Err(UsageError::new(
                "--shorts and --long are mutually exclusive; pick one.",
            ));
        }
        let video_mode = if shorts {
            Some("shorts".to_owned())
        } else if long_form {
            Some("long".to_owned())
        } else {
            None
        };

        let caption_for = parse_caption_for(&caption_for)?;
        let media_paths = video;
        let platform_list =
            platforms.map(|value| value.split(',').map(str::to_owned).collect::<Vec<String>>());
        if platform_list.is_some() && all_connected {
            return Err(UsageError::new(
                "Use either --platforms or --all, not both.",
            ));
        }

        // `--text` is the text-post spelling of `--caption`; both name the same
        // body.
        let body = text
            .clone()
            .unwrap_or_else(|| caption.clone().unwrap_or_default());

        let mut content_type = content_type;
        if media_paths.is_empty() && content_type.is_none() && text.is_some() {
            // `--text` with no file IS a text post: state it rather than
            // inferring it, so the content verdict and the route agree.
            content_type = Some("text".to_owned());
        }
        if media_paths.is_empty() && content_type.is_none() {
            return Err(UsageError::new(
                "Provide --video (a file to post), --text (a text post), or --content-type \
                 (what this post is, e.g. --content-type text).",
            ));
        }
        if !media_paths.is_empty() && body.trim().is_empty() {
            return Err(UsageError::new(
                "Provide --caption for the media you are posting.",
            ));
        }

        Ok(Self {
            media_paths,
            body,
            content_type,
            platforms: platform_list,
            all_connected,
            visibility,
            video_mode,
            caption_for,
            now,
            // `post` keys on the file (`<stem>-<content_hash[:8]>`).
            record_id: None,
            // A manual post has no source: `post_manual` passes
            // `source_platform="local"`.
            source_platform: None,
        })
    }

    /// The MCP tool's argument rules.
    ///
    /// Returns `Ok(None)` for the one shape the tool answers as a *payload*
    /// rather than an error: no `video_path` and no `content_type`, where the
    /// handler serves `{ok: false, blockers: [...], network_calls: false}`.
    pub fn from_mcp(arguments: &Value) -> Result<Option<Self>, ContentContractError> {
        let carousel_paths = string_list(arguments.get("carousel_paths"));
        let video_path = arguments
            .get("video_path")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let mut content_type = arguments
            .get("content_type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let visibility = arguments
            .get("visibility")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        // `str(args.get("text") or args.get("caption") or "")`: `text` wins.
        let body = python_or_string(arguments.get("text"))
            .or_else(|| python_or_string(arguments.get("caption")))
            .unwrap_or_default();

        let has_text = python_truthy(arguments.get("text"));
        if has_text && video_path.is_none() && content_type.is_none() {
            content_type = Some("text".to_owned());
        }
        if video_path.is_none() && content_type.is_none() {
            return Ok(None);
        }

        let mut media_paths: Vec<String> = Vec::new();
        if let Some(path) = video_path {
            media_paths.push(path);
        }
        media_paths.extend(carousel_paths);

        let platforms = match arguments.get("platforms") {
            Some(Value::Array(items)) => {
                let names: Vec<String> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                (!names.is_empty()).then_some(names)
            }
            Some(Value::String(text)) if !text.is_empty() => Some(vec![text.clone()]),
            _ => None,
        };

        let caption_for = parse_overrides(arguments.get("overrides"))?;

        // `video_mode` is the tool's per-post `--shorts`/`--long` spelling
        // (`_handle_post` passes `args.get("video_mode")` straight to
        // `post_manual`). An absent or empty value is "nothing requested", which
        // is what the CLI's two flags also mean when neither is set.
        let video_mode = arguments
            .get("video_mode")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);

        Ok(Some(Self {
            media_paths,
            body,
            content_type,
            platforms,
            all_connected: python_truthy(arguments.get("all")),
            visibility,
            video_mode,
            caption_for,
            now: python_truthy(arguments.get("force")),
            // The manual-post rule: `post`/`xpst_post` key on the file.
            record_id: None,
            // A manual post has no source: `post_manual` passes
            // `source_platform="local"`.
            source_platform: None,
        }))
    }

    /// The body the content verdict is built from, truncated to 80 characters
    /// the way the CLI's `info["caption"]` is.
    #[must_use]
    pub fn caption_preview(&self) -> String {
        self.body.chars().take(80).collect()
    }

    /// The body the MCP tool's legacy `caption` key carries (100 characters).
    #[must_use]
    pub fn mcp_caption_preview(&self) -> String {
        self.body.chars().take(100).collect()
    }
}

/// `_parse_caption_for`: `--caption-for PLATFORM=TEXT`, repeatable.
///
/// The text is never trimmed: a per-destination caption is sent verbatim. A
/// value without `=` (or with an empty platform) is a usage error, reported
/// instead of silently posting the shared caption to a destination the user
/// thought they had customised.
pub fn parse_caption_for(
    values: &[String],
) -> Result<BTreeMap<String, DestinationOverride>, UsageError> {
    let mut captions: BTreeMap<String, DestinationOverride> = BTreeMap::new();
    for raw in values {
        let (platform, text) = match raw.split_once('=') {
            Some((platform, text)) => (platform, text),
            None => {
                return Err(UsageError::new(format!(
                    "Invalid value for '--caption-for': expected PLATFORM=TEXT, got {}",
                    python_repr(raw)
                )))
            }
        };
        if platform.trim().is_empty() {
            return Err(UsageError::new(format!(
                "Invalid value for '--caption-for': expected PLATFORM=TEXT, got {}",
                python_repr(raw)
            )));
        }
        captions.insert(
            platform.trim().to_lowercase(),
            DestinationOverride {
                text: Some(text.to_owned()),
                content_type: None,
            },
        );
    }
    Ok(captions)
}

/// `parse_destination_texts`: the MCP tool's `overrides` payload.
///
/// Accepts the same two shapes `DestinationOverride::from_payload` does and
/// drops entries that carry no text, so a destination without an override keeps
/// the shared caption.
pub fn parse_overrides(
    raw: Option<&Value>,
) -> Result<BTreeMap<String, DestinationOverride>, ContentContractError> {
    let mut out: BTreeMap<String, DestinationOverride> = BTreeMap::new();
    let Some(Value::Object(entries)) = raw else {
        return Ok(out);
    };
    for (name, value) in entries {
        let over = DestinationOverride::from_payload(Some(value))?;
        let key = name.trim().to_lowercase();
        if !key.is_empty() && over.text.is_some() {
            out.insert(key, over);
        }
    }
    Ok(out)
}

/// `str(value)` for a JSON scalar, or `None` when Python's `or` would fall
/// through (absent, `null`, `false`, `0`, `""`).
fn python_or_string(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if !python_truthy(Some(value)) {
        return None;
    }
    Some(match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    })
}

/// Python truthiness for a JSON value.
fn python_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) if !text.is_empty() => vec![text.clone()],
        _ => Vec::new(),
    }
}

/// `repr()` for a string, which is what Click's `BadParameter` prints.
fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other if other == quote => {
                out.push('\\');
                out.push(other);
            }
            other => out.push(other),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(text: Option<&str>) -> Result<PostRequest, UsageError> {
        PostRequest::from_cli(CliArguments {
            text: text.map(str::to_owned),
            ..CliArguments::default()
        })
    }

    #[test]
    fn a_text_flag_with_no_file_is_a_text_post() {
        let request = cli(Some("hello")).expect("valid");
        assert_eq!(request.content_type.as_deref(), Some("text"));
        assert_eq!(request.body, "hello");
        assert!(request.media_paths.is_empty());
    }

    #[test]
    fn a_bare_invocation_is_the_shipped_usage_error() {
        let error = cli(None).expect_err("nothing to post");
        assert_eq!(
            error.message,
            "Provide --video (a file to post), --text (a text post), or --content-type (what \
             this post is, e.g. --content-type text)."
        );
    }

    #[test]
    fn shorts_and_long_are_mutually_exclusive() {
        let error = PostRequest::from_cli(CliArguments {
            text: Some("x".to_owned()),
            shorts: true,
            long_form: true,
            ..CliArguments::default()
        })
        .expect_err("both modes");
        assert_eq!(
            error.message,
            "--shorts and --long are mutually exclusive; pick one."
        );
    }

    #[test]
    fn platforms_and_all_are_mutually_exclusive() {
        let error = PostRequest::from_cli(CliArguments {
            text: Some("x".to_owned()),
            platforms: Some("x".to_owned()),
            all_connected: true,
            ..CliArguments::default()
        })
        .expect_err("both");
        assert_eq!(error.message, "Use either --platforms or --all, not both.");
    }

    #[test]
    fn media_without_a_caption_is_refused() {
        let error = PostRequest::from_cli(CliArguments {
            video: vec!["clip.mp4".to_owned()],
            caption: Some("   ".to_owned()),
            ..CliArguments::default()
        })
        .expect_err("no caption");
        assert_eq!(
            error.message,
            "Provide --caption for the media you are posting."
        );
    }

    #[test]
    fn a_caption_for_value_without_an_equals_is_a_usage_error() {
        let error = parse_caption_for(&["x".to_owned()]).expect_err("no separator");
        assert_eq!(
            error.message,
            "Invalid value for '--caption-for': expected PLATFORM=TEXT, got 'x'"
        );
    }

    #[test]
    fn a_caption_for_value_is_never_trimmed() {
        let captions = parse_caption_for(&[" X = short copy ".to_owned()]).expect("valid");
        let over = captions.get("x").expect("x");
        assert_eq!(over.text.as_deref(), Some(" short copy "));
    }

    #[test]
    fn the_mcp_tool_answers_none_for_a_request_with_nothing_to_post() {
        let arguments = serde_json::json!({"caption": "hello"});
        assert!(PostRequest::from_mcp(&arguments).expect("parsed").is_none());
    }

    #[test]
    fn the_mcp_tool_treats_text_with_no_file_as_a_text_post() {
        let arguments = serde_json::json!({"text": "hello"});
        let request = PostRequest::from_mcp(&arguments)
            .expect("parsed")
            .expect("a request");
        assert_eq!(request.content_type.as_deref(), Some("text"));
        assert_eq!(request.body, "hello");
    }

    #[test]
    fn the_mcp_tool_prefers_text_over_caption() {
        let arguments = serde_json::json!({"text": "from text", "caption": "from caption"});
        let request = PostRequest::from_mcp(&arguments)
            .expect("parsed")
            .expect("a request");
        assert_eq!(request.body, "from text");
    }

    #[test]
    fn the_mcp_tool_builds_the_media_list_in_python_order() {
        let arguments = serde_json::json!({
            "video_path": "a.mp4",
            "carousel_paths": ["b.mp4", "c.mp4"],
            "caption": "x",
        });
        let request = PostRequest::from_mcp(&arguments)
            .expect("parsed")
            .expect("a request");
        assert_eq!(request.media_paths, vec!["a.mp4", "b.mp4", "c.mp4"]);
    }

    #[test]
    fn an_override_without_text_is_dropped() {
        let arguments = serde_json::json!({
            "text": "hello",
            "overrides": {"x": {"content_type": "text"}, "threads": "short"},
        });
        let request = PostRequest::from_mcp(&arguments)
            .expect("parsed")
            .expect("a request");
        assert!(!request.caption_for.contains_key("x"));
        assert_eq!(
            request
                .caption_for
                .get("threads")
                .and_then(|over| over.text.as_deref()),
            Some("short")
        );
    }
}
