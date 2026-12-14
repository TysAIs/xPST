//! The two commands that *run* the dashboard server: `xpst dashboard` and
//! `xpst ui`.
//!
//! Parity targets: `src/xpst/cli.py::dashboard` (line 4693) and `::ui` (4776),
//! with `src/xpst/dashboard/server.py::{start_dashboard, serve_ui,
//! _ui_dist_dir, UI_BUILD_HINT}`.
//!
//! Both commands are long-running servers, so the parity surface is not a
//! payload: it is the startup text, the port the socket answers on, the
//! readiness line, and the exit code a signal produces. The pieces that are
//! pure functions of the profile live here (so the CLI and any future surface
//! share one implementation); the socket and the signal handling live in
//! `xpst-api::serve`, and the CLI owns the two exit-code contracts.
//!
//! # What is reproduced, and what is not
//!
//! Reproduced, byte for byte, on a piped stdout (the mode every script and the
//! parity harness, removed in M0.2, used):
//!
//! * `dashboard`'s two startup lines and the blank line after them;
//! * `ui`'s `Starting xPST UI on <url> ...` line, the `No web UI build found`
//!   warning, the readiness line (text and `--json`), and the `ui_built` flag;
//! * the Rich INFO/WARNING block the engine logs to stderr while it starts
//!   (credential-store mode, token readiness, the accepted-credential count,
//!   the non-loopback warning), including `omit_repeated_times`;
//! * uvicorn's own lifecycle lines (`Started server process [pid]`,
//!   `Uvicorn running on <url> (Press CTRL+C to quit)`, the shutdown block) and
//!   its access-log line for each request.
//!
//! Not reproduced, and named in the ledger's deviations:
//!
//! * the live-auth cache warm-up (`dashboard/api.py::warm_auth_status_cache`),
//!   which probes every configured platform in a background thread. The Rust
//!   engine has no live prober yet, so it starts without one — the same
//!   divergence `xpst-api` already records for `/api/providers`;
//! * `ui`'s browser launch (`webbrowser.open`). `--no-browser` is the parity
//!   surface; without it the Rust engine prints the same lines and does not
//!   open a browser, because a headless engine has no default browser to open
//!   and a wrong one is worse than none;
//! * the `Aborted!` line Click prints when a command raises `Abort` after
//!   SIGINT. The exit code (1) is reproduced; the line is Click's, not the
//!   command's;
//! * the frames of the traceback uvicorn logs when the port cannot be bound
//!   (`OverflowError: bind(): port must be 0-65535.`). The exception line and
//!   the exit code (1) are reproduced; the frames name `asyncio`, `uvicorn` and
//!   the interpreter's install path, which a compiled engine has no equivalent
//!   of.

use std::path::{Path, PathBuf};

use xpst_config::output::{boolean, integer, object, string, write_python_json};
use xpst_config::Value;

use crate::paths;

/// `UI_BUILD_HINT` (`dashboard/server.py:229`), verbatim.
pub const UI_BUILD_HINT: &str =
    "the web UI bundle was not found, so this server serves the placeholder page \
and the JSON API only — #/phone is unreachable. The published wheel includes \
the UI; from a source checkout run `cd ui && npm install && npm run build`, \
or point XPST_UI_DIST at a build directory.";

/// `_ui_dist_dir()`: the built web UI, if one is available.
///
/// Search order, exactly Python's: `XPST_UI_DIST` (an explicit build, and a
/// set-but-empty directory is a *miss*, not a fall-through), then the wheel's
/// packaged `webui/` directory, then `<repo>/ui/dist`. A candidate counts only
/// when it holds an `index.html`.
///
/// The packaged directory is a property of the *Python* install
/// (`xpst/dashboard/webui`), so a compiled engine cannot have one; the
/// `XPST_UI_DIST` override is how a packaged Rust build points at the bundle it
/// ships. That is recorded as a deviation rather than guessed at.
#[must_use]
pub fn ui_dist_dir() -> Option<PathBuf> {
    if let Some(override_dir) = std::env::var_os("XPST_UI_DIST") {
        let candidate = PathBuf::from(override_dir);
        return (candidate.join("index.html").is_file()).then_some(candidate);
    }
    let candidate = repo_ui_dist();
    (candidate.join("index.html").is_file()).then_some(candidate)
}

/// `<repo>/ui/dist`, resolved the way `Path(__file__).parents[3] / "ui" / "dist"`
/// resolves it for a source checkout.
///
/// A compiled binary has no `__file__`, so the checkout is found from the
/// executable: `target/<profile>/xpst` sits two levels under the repository
/// root. A binary installed anywhere else simply has no source checkout, which
/// is the honest answer — `None`, and the placeholder page.
fn repo_ui_dist() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    // target/<profile>/xpst → target/<profile> → target → repo
    let root = exe
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    root.join("ui").join("dist")
}

/// The `dashboard` startup block, as Python prints it on a piped stdout.
///
/// `console.print(f"[bold blue]Starting xPST Dashboard on http://{host}:{port}[/bold blue]")`
/// then `console.print("[dim]Press Ctrl+C to stop[/dim]\n")` — the trailing
/// `\n` inside the second print is what produces the blank line.
#[must_use]
pub fn dashboard_banner(host: &str, port: &str) -> String {
    format!("Starting xPST Dashboard on http://{host}:{port}\nPress Ctrl+C to stop\n\n")
}

/// The `ui` startup block for a piped stdout.
///
/// `Starting xPST UI on <url> ...` and, when no build exists, the wrapped
/// `No web UI build found: <hint>` warning. Rich wraps at the console width
/// (80 when stdout is not a TTY), which is why the hint is folded here rather
/// than printed as one long line.
#[must_use]
pub fn ui_banner(host: &str, port: &str, ui_built: bool, width: usize) -> String {
    let mut text = format!("Starting xPST UI on http://{host}:{port} ...\n");
    if !ui_built {
        let warning = format!("No web UI build found: {UI_BUILD_HINT}");
        for line in crate::wrap::wrap(&warning, width) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    text
}

/// The `ui` readiness line in text mode: `xPST UI ready at <url> (pid <pid>)`
/// then `Press Ctrl+C to stop`.
#[must_use]
pub fn ui_ready_text(url: &str, pid: u32) -> String {
    format!("xPST UI ready at {url} (pid {pid})\nPress Ctrl+C to stop\n")
}

/// The `ui --json` readiness payload: `{"url", "pid", "ui_built"}`, in that
/// order, rendered with `json_output`'s separators.
#[must_use]
pub fn ui_ready_payload(url: &str, pid: u32, ui_built: bool) -> Value {
    object(vec![
        ("url", string(url)),
        ("pid", integer(i64::from(pid))),
        ("ui_built", boolean(ui_built)),
    ])
}

/// Write the `ui --json` readiness line the way `json_output(payload, True)`
/// does: one line, Python separators, trailing newline.
pub fn write_ui_ready_json(
    out: &mut dyn std::io::Write,
    url: &str,
    pid: u32,
    ui_built: bool,
) -> std::io::Result<()> {
    write_python_json(out, &ui_ready_payload(url, pid, ui_built))
}

/// The profile directory both commands serve from.
///
/// `cli.py` resolves it as `get_config_dir()`, then — when the config loads —
/// `cfg.config_dir`, which is the *parent of the config file*. The two agree
/// for the default profile and for `XPST_CONFIG_DIR`; they differ only for an
/// explicit `--config` in another directory, where Python uses that file's
/// parent. `config_path` is the already-resolved file (the CLI's bootstrap
/// materializes a first-run default), so its parent is the answer in every
/// case.
#[must_use]
pub fn profile_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `get_config_dir()` with Python's `expandvars` + `expanduser` applied.
///
/// `XPST_CONFIG_DIR` is the isolation hook installers and tests use, and Python
/// expands `~` and `$VARS` in it before using it as a path. A literal
/// `~/profile` that never got expanded would create a directory named `~`.
#[must_use]
pub fn expanded_config_dir() -> Option<PathBuf> {
    let raw = std::env::var_os("XPST_CONFIG_DIR")?;
    let text = raw.to_string_lossy().to_string();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return paths::config_dir();
    }
    Some(PathBuf::from(expand_user(&expand_vars(trimmed))))
}

/// `os.path.expandvars` for the `$NAME` / `${NAME}` forms.
fn expand_vars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        if index + 1 < chars.len() && chars[index + 1] == '{' {
            if let Some(end) = chars[index + 2..].iter().position(|ch| *ch == '}') {
                let name: String = chars[index + 2..index + 2 + end].iter().collect();
                match std::env::var(&name) {
                    Ok(value) => out.push_str(&value),
                    Err(_) => out.extend(&chars[index..index + 3 + end]),
                }
                index += 3 + end;
                continue;
            }
        }
        let start = index + 1;
        let mut end = start;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
            end += 1;
        }
        if end == start {
            out.push('$');
            index += 1;
            continue;
        }
        let name: String = chars[start..end].iter().collect();
        match std::env::var(&name) {
            Ok(value) => out.push_str(&value),
            Err(_) => out.extend(&chars[index..end]),
        }
        index = end;
    }
    out
}

/// `os.path.expanduser`: a leading `~` or `~/…` becomes `$HOME`.
fn expand_user(text: &str) -> String {
    if text == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| text.to_string());
    }
    if let Some(rest) = text.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dashboard_banner_is_pythons_two_lines_and_a_blank() {
        assert_eq!(
            dashboard_banner("127.0.0.1", "8080"),
            "Starting xPST Dashboard on http://127.0.0.1:8080\nPress Ctrl+C to stop\n\n"
        );
    }

    #[test]
    fn the_dashboard_banner_prints_the_requested_port_even_when_it_cannot_bind() {
        // Python prints the value Click converted, then fails to bind it.
        assert_eq!(
            dashboard_banner("127.0.0.1", "70000"),
            "Starting xPST Dashboard on http://127.0.0.1:70000\nPress Ctrl+C to stop\n\n"
        );
    }

    #[test]
    fn the_ui_banner_wraps_the_missing_build_hint_at_eighty_columns() {
        let text = ui_banner("127.0.0.1", "8080", false, 80);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Starting xPST UI on http://127.0.0.1:8080 ...");
        assert!(
            lines[1]
                .starts_with("No web UI build found: the web UI bundle was not found, so this "),
            "{:?}",
            lines[1]
        );
        assert!(lines.iter().all(|line| line.chars().count() <= 80));
        assert!(text.ends_with("build directory.\n"));
    }

    #[test]
    fn a_built_ui_prints_no_warning() {
        let text = ui_banner("127.0.0.1", "8080", true, 80);
        assert_eq!(text, "Starting xPST UI on http://127.0.0.1:8080 ...\n");
    }

    #[test]
    fn the_json_readiness_payload_keeps_pythons_key_order() {
        let payload = ui_ready_payload("http://127.0.0.1:8080", 4242, false);
        let rendered = xpst_config::python_style_json(&payload).expect("renders");
        assert_eq!(
            rendered,
            r#"{"url": "http://127.0.0.1:8080", "pid": 4242, "ui_built": false}"#
        );
    }

    #[test]
    fn expand_vars_handles_both_forms_and_leaves_unknown_names_alone() {
        // The test process shares its environment, so only the shapes that do
        // not depend on a value are asserted here.
        assert_eq!(expand_vars("no-vars"), "no-vars");
        assert_eq!(
            expand_vars("$XPST_DEFINITELY_UNSET_VAR/x"),
            "$XPST_DEFINITELY_UNSET_VAR/x"
        );
        assert_eq!(
            expand_vars("${XPST_DEFINITELY_UNSET_VAR}/x"),
            "${XPST_DEFINITELY_UNSET_VAR}/x"
        );
        assert_eq!(expand_vars("a$"), "a$");
    }
}
