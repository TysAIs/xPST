//! `xpst dashboard` and `xpst ui` — the two commands that run the dashboard
//! server.
//!
//! Parity targets: `src/xpst/cli.py::dashboard` (4693) and `::ui` (4776), with
//! `src/xpst/dashboard/server.py::{start_dashboard, serve_ui}`.
//!
//! Both are long-running servers, so the parity surface is the startup text,
//! the port the socket answers on, the readiness line, and the exit code a
//! signal produces — not a payload. The pure parts (banners, the readiness
//! document, `_ui_dist_dir`) live in `xpst_surface::server_launch`; the socket
//! and the signal handling live in `xpst_api::serve`; this module owns the two
//! exit-code contracts and the stderr log block.
//!
//! # Exit codes, measured from the shipped engine
//!
//! | Situation | Python | Here |
//! |---|---|---|
//! | `dashboard`, SIGINT | 0 | 0 |
//! | `dashboard`, SIGTERM | 143 (killed by the signal) | 143 |
//! | `dashboard`, port taken | 3 | 3 |
//! | `dashboard`, port outside 0-65535 | 1 (`OverflowError`) | 1 |
//! | `ui`, SIGINT | 1 (Click's `Aborted!`) | 1 |
//! | `ui`, SIGTERM | 143 (killed by the signal) | 143 |
//! | `ui`, port outside 0-65535 | 1 (`OverflowError`) | 1 |
//!
//! `dashboard` swallows the interrupt because `uvicorn.run` catches
//! `KeyboardInterrupt` and returns; `ui` runs `uvicorn.Server.run` directly, so
//! the interrupt escapes into Click, which prints `Aborted!` and exits 1. Both
//! re-raise a captured SIGTERM, so the process dies of the signal and a shell
//! reports 128 + 15. All of them are reproduced deliberately: a script that
//! branches on the code must see the same number from either engine.
//!
//! A port outside `0..=65535` is not a usage error — Click's `int` accepts it
//! and the banner prints it — so the refusal happens where Python's does, in
//! the bind: the startup block, three uvicorn lines, then
//! `OverflowError: bind(): port must be 0-65535.` and exit 1, with no shutdown
//! block. `--port 0` is a real request for an ephemeral port and serves.
//!
//! # The one `envvar=`
//!
//! `dashboard --port` declares `envvar="XPST_DASHBOARD_PORT"`
//! (`cli.py:4686`, documented in `docs/troubleshooting.md`). Precedence is
//! Click's: the flag, then the variable, then 8080; an empty value is unset,
//! and a non-integer is the same exit-2 usage error as `--port abc`. The
//! manifest records the name (`ParamSpec::envvar`), so the parity test fails if
//! the Python tree grows another one and this engine does not read it.
//!
//! # What the server serves
//!
//! The same `xpst-api` router the crate's parity tests cover: 23 of the 57
//! Python routes answer, and every other route answers a typed `501` naming
//! what is missing. `dashboard` and `ui` differ only in their startup text and
//! their exit codes — Python's `serve_ui` builds the same FastAPI app as
//! `start_dashboard`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use clap::ArgMatches;
use xpst_api::{AppState, AuthConfig};
use xpst_auth::credentials::CredentialStore;
use xpst_config::Value;
use xpst_surface::server_launch;
use xpst_surface::wrap::{console_width, Log};

use crate::commands::api_token::{ensure_api_token, API_TOKEN_KEY};
use crate::commands::bootstrap;
use crate::{clickargs, exit, flag, leaf_flag, leaf_string, pythonnum, GlobalOptions};

/// `_LOOPBACK_HOSTS` (`dashboard/server.py`): the spellings that mean "this
/// machine", and therefore the ones that keep reads open.
const LOOPBACK_HOSTS: &[&str] = &["127.0.0.1", "localhost", "::1"];

/// `API_TOKEN_KEY`'s env override (`dashboard/auth.py::ENV_API_TOKEN`).
const ENV_API_TOKEN: &str = "XPST_API_TOKEN";
/// The desktop shell's per-launch token (`ENV_UI_TOKEN`).
const ENV_UI_TOKEN: &str = "XPST_UI_TOKEN";

/// `host not in _LOOPBACK_HOSTS`.
fn is_loopback(host: &str) -> bool {
    LOOPBACK_HOSTS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(host.trim()))
}

/// The profile both commands serve from.
///
/// `cli.py` starts from `get_config_dir()` and replaces it with
/// `cfg.config_dir` when the config loads; `config.config_dir` is the parent of
/// the config file, so the resolved file's parent is the answer in every case
/// (default profile, `XPST_CONFIG_DIR`, and an explicit `--config`).
fn profile_dir(global: &GlobalOptions) -> Result<(PathBuf, bool), bootstrap::BootstrapError> {
    // `XPSTConfig.load` logs `Created default config at <path>` when it
    // materializes a first-run file, and that line is the first thing on
    // stderr for a fresh profile — so whether the file existed has to be
    // observed before the bootstrap creates it.
    let existed = bootstrap::config_file(global).is_some_and(|path| path.exists());
    let config_path = bootstrap::ensure_config(global)?;
    Ok((server_launch::profile_dir(&config_path), !existed))
}

/// `_load_dashboard_auth`: the Basic login from `monitoring.dashboard_*`.
///
/// A config that cannot be read yields `("", "")` in Python, which the caller
/// treats as "no Basic login" — the fail-closed `DenyAllMiddleware` is a
/// separate check. Here a missing or unreadable file is the same empty pair.
fn dashboard_login(dir: &std::path::Path) -> (String, String) {
    let path = dir.join("config.yaml");
    let Ok(document) = xpst_config::ConfigDocument::read(&path) else {
        return (String::new(), String::new());
    };
    let section = document.raw().get("monitoring");
    let text = |field: &str| {
        section
            .and_then(|section| section.get(field))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    (text("dashboard_username"), text("dashboard_password_hash"))
}

/// `env_tokens()`: the non-empty `XPST_API_TOKEN` / `XPST_UI_TOKEN` values.
fn env_tokens() -> Vec<String> {
    [ENV_API_TOKEN, ENV_UI_TOKEN]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect()
}

/// The auth rule for this bind, built the way `_create_app` builds it.
///
/// `accepted_tokens(config_dir, extra=[ui_token])` is the persisted dashboard
/// token plus the environment overrides plus the per-launch token; the Basic
/// login comes from the config. A non-loopback bind flips `/api` reads to
/// credentialed, which is also what makes the bind legal at all.
fn auth_config(
    dir: &std::path::Path,
    ui_token: Option<&str>,
    require_read_auth: bool,
) -> AuthConfig {
    let (username, password_hash) = dashboard_login(dir);
    let mut auth = AuthConfig::new().with_config_dir(dir);
    if !username.is_empty() && !password_hash.is_empty() {
        auth = auth.with_basic(username, password_hash);
    }
    for token in env_tokens() {
        auth = auth.with_token(token);
    }
    if let Some(token) = ui_token {
        auth = auth.with_token(token);
    }
    auth.with_read_auth(require_read_auth)
}

/// The credential-store mode line Python logs when the store is constructed.
///
/// `CredentialStore.__init__` logs one of three sentences depending on
/// `XPST_NO_KEYRING` / `XPST_USE_KEYRING`. The Rust engine has no keyring
/// backend, so the two keyring branches are reported as what they are: the
/// encrypted file store, which is what it uses either way.
fn credential_store_line() -> &'static str {
    let truthy = |name: &str| {
        std::env::var(name)
            .map(|value| matches!(value.to_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false)
    };
    if truthy("XPST_NO_KEYRING") {
        "Keyring disabled by XPST_NO_KEYRING. Using encrypted file storage."
    } else {
        "Using encrypted file storage (set XPST_USE_KEYRING=1 for OS keychain)."
    }
}

/// The `RichHandler` block Python logs while the app is built, in order.
///
/// `_create_app` constructs the credential store (one line), ensures the API
/// token (one line, only when it had to be created), and reports the accepted
/// credential count. A non-loopback bind adds the two `start_dashboard` lines
/// *before* the store is touched, which is why they are passed in.
#[allow(clippy::too_many_arguments)]
fn log_startup(
    log: &mut Log,
    err: &mut dyn Write,
    dir: &std::path::Path,
    host: &str,
    port: &str,
    created_config: bool,
    log_start_line: bool,
    token_created: bool,
    accepted: usize,
) {
    if created_config {
        let _ = log.info(
            err,
            &format!(
                "Created default config at {}",
                dir.join("config.yaml").display()
            ),
        );
    }
    // `start_dashboard` logs this line for every bind, loopback included;
    // `serve_ui` builds the app directly and never logs it.
    if log_start_line {
        let _ = log.info(
            err,
            &format!("Starting xPST API Dashboard on http://{host}:{port}"),
        );
    }
    if !is_loopback(host) {
        let _ = log.info(
            err,
            &format!(
                "Dashboard is binding to a non-loopback address ({host}). Read AND write \
                 routes now require a credential: Basic auth when configured, the API \
                 token, or a paired device token (`xpst pair`)."
            ),
        );
        let (username, password_hash) = dashboard_login(dir);
        if username.is_empty() || password_hash.is_empty() {
            let _ = log.warning(
                err,
                &format!(
                    "Dashboard is binding to a non-loopback address ({host}) without Basic \
                     auth configured. Read and write routes require the API token or a \
                     paired device token (`xpst pair`); an unpaired phone gets 401 instead \
                     of an anonymous view."
                ),
            );
        }
    }
    let _ = log.info(err, credential_store_line());
    if token_created {
        let _ = log.info(
            err,
            "Dashboard API token ready (encrypted credential store).",
        );
    }
    let _ = log.info(
        err,
        &format!("Mutating routes require the API token ({accepted} credential(s) accepted)."),
    );
}

/// uvicorn's `DefaultFormatter` line: `LEVEL:` padded to nine cells, then the
/// message.
///
/// `levelprefix = levelname + ":" + " " * (8 - len(levelname))` — the padding
/// counts the level *name*, so the prefix is always nine cells: `INFO:     `
/// (five spaces) and `ERROR:    ` (four). The format string then adds one more
/// space before the message.
fn uvicorn_line(err: &mut dyn Write, level: &str, message: &str) {
    let padding = " ".repeat(8usize.saturating_sub(level.len()));
    let _ = writeln!(err, "{level}:{padding} {message}");
}

/// The uvicorn access-log line for one request, on stdout.
///
/// `AccessFormatter` renders `%(levelprefix)s %(client_addr)s - "%(request_line)s" %(status_code)s`
/// with `client_addr` as `host:port`; the access logger writes to stdout, which
/// is why a request shows up in the middle of the command's own output.
pub fn access_line(out: &mut dyn Write, client: &str, request_line: &str, status: u16) {
    let _ = writeln!(
        out,
        "INFO:     {client} - \"{request_line}\" {status} {}",
        status_text(status)
    );
}

/// `http.HTTPStatus(status).phrase` — the reason phrase uvicorn appends.
fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Request Entity Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "",
    }
}

/// The port text Click would hand the callback: the flag when given, else the
/// declared `envvar` (`XPST_DASHBOARD_PORT`), else the declared default.
///
/// Click's precedence, and the reason the env var is read here rather than in
/// the handler: `dashboard --port` is the only option in the tree with an
/// `envvar=`, and dropping it silently is what the manifest now prevents.
fn dashboard_port_text(leaf: Option<&ArgMatches>) -> String {
    clickargs::leaf_option_text(leaf, &["dashboard".to_string()], "port")
        .unwrap_or_else(|| "8080".to_string())
}

/// The port text for `ui`, which declares no `envvar`.
fn ui_port_text(leaf: Option<&ArgMatches>) -> String {
    clickargs::leaf_option_text(leaf, &["ui".to_string()], "port")
        .unwrap_or_else(|| "8080".to_string())
}

/// The requested port as a bindable `u16`, or the requested text when it does
/// not fit one.
///
/// Click's `int` accepts any integer, and Python's socket raises
/// `OverflowError` for a value outside `0..=65535` — *after* the banner has
/// printed the requested value. So the refusal keeps the text (the banner must
/// say `:70000`, not `:0`) and the caller reports it instead of binding an
/// ephemeral port nobody asked for. `--port 0` is a real request for an
/// ephemeral port and stays `Ok(0)`.
fn port_of(raw: &str) -> Result<u16, String> {
    let canonical = pythonnum::int_text(raw).unwrap_or_else(|| raw.to_string());
    canonical.parse::<u16>().map_err(|_| canonical)
}

/// The port text the banners and the startup block print: the requested value
/// as Click converted it, whether or not it can be bound.
fn banner_port(port: &Result<u16, String>) -> String {
    match port {
        Ok(value) => value.to_string(),
        Err(raw) => raw.clone(),
    }
}

/// The `OverflowError` uvicorn's `Server.startup` raises for a port that does
/// not fit a socket address.
///
/// Python logs the whole traceback as one record: the first line carries the
/// `ERROR:` prefix and the frames follow, ending with the bare exception line.
/// The frames name `asyncio`, `uvicorn` and the interpreter's own install path —
/// a property of the Python installation, not of the engine — so the engine
/// prints the exception line itself, bare, exactly as Python's traceback body
/// does. The ledger recorded the frames as a named deviation; the
/// `server_launch` test collapses them to a marker.
fn overflow_line(err: &mut dyn Write) {
    let _ = writeln!(err, "OverflowError: bind(): port must be 0-65535.");
}

/// The host from `--host`.
fn host_of(leaf: Option<&ArgMatches>) -> String {
    leaf_string(leaf, "opt:host").unwrap_or_else(|| "127.0.0.1".to_string())
}

/// Run `dashboard`.
pub fn dashboard(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let (dir, created_config) = match profile_dir(global) {
        Ok(found) => found,
        Err(error) => return bootstrap::report(out, err, &error),
    };
    let host = host_of(leaf);
    let port_text = dashboard_port_text(leaf);
    let port = port_of(&port_text);

    // The two lines Python prints before it touches the server, then the blank
    // line the second print's trailing `\n` produces. The banner carries the
    // *requested* port, which is why it is rendered from the text: Python
    // prints `:70000` and then fails to bind it.
    let banner_port = banner_port(&port);
    let _ = write!(
        out,
        "{}",
        server_launch::dashboard_banner(&host, &banner_port)
    );
    let _ = out.flush();

    let require_read_auth = !is_loopback(&host);
    let extra_tokens = 0;
    let log_start_line = true;
    // `accepted_tokens` ensures the persisted dashboard token exists before it
    // reports the count, so the token must be created here — before the auth
    // rule is built — or the server logs "0 credential(s) accepted" and then
    // 401s every mutation because nothing it accepts was ever loaded.
    let (created, accepted, token) = ensure_token(&dir, extra_tokens);
    let auth = auth_config(&dir, None, require_read_auth);
    let auth = match token {
        Some(token) => auth.with_token(token),
        None => auth,
    };

    // A port outside `u16` never reaches the socket: Python's `sock.bind`
    // raises `OverflowError` after the app is built, so the startup block and
    // the three uvicorn lines are already on stderr, and the process exits 1
    // with no shutdown block.
    let Ok(port) = port else {
        let mut log = Log::new();
        log_startup(
            &mut log,
            err,
            &dir,
            &host,
            &banner_port,
            created_config,
            log_start_line,
            created,
            accepted,
        );
        uvicorn_line(
            err,
            "INFO",
            &format!("Started server process [{}]", std::process::id()),
        );
        uvicorn_line(err, "INFO", "Waiting for application startup.");
        uvicorn_line(err, "INFO", "Application startup complete.");
        overflow_line(err);
        return exit::GENERAL;
    };

    let bound = match xpst_api::bind(&host, port, &auth) {
        Ok(bound) => bound,
        Err(error) => {
            // uvicorn's `Server.startup` logs the bind failure and exits 3
            // (`STARTUP_FAILURE`), after the app has been built — so the
            // startup log block is already on stderr when this happens.
            let mut log = Log::new();
            log_startup(
                &mut log,
                err,
                &dir,
                &host,
                &banner_port,
                created_config,
                log_start_line,
                created,
                accepted,
            );
            uvicorn_line(
                err,
                "INFO",
                &format!("Started server process [{}]", std::process::id()),
            );
            uvicorn_line(err, "INFO", "Waiting for application startup.");
            uvicorn_line(err, "INFO", "Application startup complete.");
            uvicorn_line(err, "ERROR", &error.to_string());
            uvicorn_line(err, "INFO", "Waiting for application shutdown.");
            uvicorn_line(err, "INFO", "Application shutdown complete.");
            return 3;
        }
    };

    let mut log = Log::new();
    log_startup(
        &mut log,
        err,
        &dir,
        &host,
        &banner_port,
        created_config,
        log_start_line,
        created,
        accepted,
    );
    let pid = std::process::id();
    uvicorn_line(err, "INFO", &format!("Started server process [{pid}]"));
    uvicorn_line(err, "INFO", "Waiting for application startup.");
    uvicorn_line(err, "INFO", "Application startup complete.");

    let state = Arc::new(AppState::new(&dir).with_auth(auth));
    let local_port = bound.local_port;
    let url = format!("http://{host}:{local_port}");
    let ready_url = url.clone();
    let served = xpst_api::serve_with(
        state,
        bound,
        move |_port| {
            uvicorn_line(
                &mut std::io::stderr(),
                "INFO",
                &format!("Uvicorn running on {ready_url} (Press CTRL+C to quit)"),
            );
        },
        |peer, request_line, status| {
            access_line(
                &mut std::io::stdout(),
                &peer.to_string(),
                request_line,
                status,
            );
        },
    );

    match served {
        Ok(signal) => {
            uvicorn_line(err, "INFO", "Shutting down");
            uvicorn_line(err, "INFO", "Waiting for application shutdown.");
            uvicorn_line(err, "INFO", "Application shutdown complete.");
            uvicorn_line(err, "INFO", &format!("Finished server process [{pid}]"));
            // `uvicorn.run` catches `KeyboardInterrupt` and returns, so a
            // SIGINT is a clean exit; SIGTERM is re-raised by
            // `capture_signals` and kills the process, which a shell reports as
            // 128 + 15. Both are reproduced.
            if signal == 15 {
                128 + 15
            } else {
                exit::SUCCESS
            }
        }
        Err(error) => {
            uvicorn_line(err, "ERROR", &error.to_string());
            exit::GENERAL
        }
    }
}

/// Run `ui`.
pub fn ui(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let (dir, created_config) = match profile_dir(global) {
        Ok(found) => found,
        Err(error) => return bootstrap::report(out, err, &error),
    };
    let host = host_of(leaf);
    let port_text = ui_port_text(leaf);
    let port = port_of(&port_text);
    let json = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    // `--no-browser` is accepted and recorded; the Rust engine never opens a
    // browser (see the module docs), so the flag changes nothing it does.
    let _no_browser = leaf_flag(leaf, "opt:no-browser");

    // Resolved before the server starts so the readiness payload and the
    // warning describe what will actually be served, not what should be.
    let ui_dist = server_launch::ui_dist_dir();
    let ui_built = ui_dist.is_some();

    // `ui` prints its banner only in text mode, and the banner carries the
    // requested port — `ui -p 70000` prints nothing on stdout in either mode
    // and fails on stderr, exactly like Python.
    let banner_port = banner_port(&port);
    if !json {
        let _ = write!(
            out,
            "{}",
            server_launch::ui_banner(&host, &banner_port, ui_built, console_width())
        );
        let _ = out.flush();
    }

    let require_read_auth = !is_loopback(&host);
    // `serve_ui` mints a per-launch token for the browser session; it is
    // accepted by the server either way, so the credential count matches
    // Python's (the persisted token plus this one).
    let ui_token = crate::commands::api_token::generate_token();
    let extra_tokens = 1;
    let log_start_line = false;
    // Same order as `dashboard`: `accepted_tokens` ensures the persisted token
    // before it reports the count, so the token exists before the auth rule is
    // built and the server actually accepts what it advertises.
    let (created, accepted, token) = ensure_token(&dir, extra_tokens);
    let auth = auth_config(&dir, Some(&ui_token), require_read_auth);
    let auth = match token {
        Some(token) => auth.with_token(token),
        None => auth,
    };

    // A port outside `u16` fails inside uvicorn's startup, after the app is
    // built: the startup block and three uvicorn lines, then the exception,
    // then exit 1 with no shutdown block and no readiness line.
    let Ok(port) = port else {
        let mut log = Log::new();
        log_startup(
            &mut log,
            err,
            &dir,
            &host,
            &banner_port,
            created_config,
            log_start_line,
            created,
            accepted,
        );
        uvicorn_line(
            err,
            "INFO",
            &format!("Started server process [{}]", std::process::id()),
        );
        uvicorn_line(err, "INFO", "Waiting for application startup.");
        uvicorn_line(err, "INFO", "Application startup complete.");
        overflow_line(err);
        return exit::GENERAL;
    };

    let bound = match xpst_api::bind(&host, port, &auth) {
        Ok(bound) => bound,
        Err(error) => {
            let mut log = Log::new();
            log_startup(
                &mut log,
                err,
                &dir,
                &host,
                &banner_port,
                created_config,
                log_start_line,
                created,
                accepted,
            );
            uvicorn_line(
                err,
                "INFO",
                &format!("Started server process [{}]", std::process::id()),
            );
            uvicorn_line(err, "INFO", "Waiting for application startup.");
            uvicorn_line(err, "INFO", "Application startup complete.");
            uvicorn_line(err, "ERROR", &error.to_string());
            uvicorn_line(err, "INFO", "Waiting for application shutdown.");
            uvicorn_line(err, "INFO", "Application shutdown complete.");
            return 3;
        }
    };

    let mut log = Log::new();
    log_startup(
        &mut log,
        err,
        &dir,
        &host,
        &banner_port,
        created_config,
        log_start_line,
        created,
        accepted,
    );
    if let Some(dist) = &ui_dist {
        let _ = log.info(err, &format!("Serving web UI from {}", dist.display()));
    }
    let pid = std::process::id();
    uvicorn_line(err, "INFO", &format!("Started server process [{pid}]"));
    uvicorn_line(err, "INFO", "Waiting for application startup.");
    uvicorn_line(err, "INFO", "Application startup complete.");

    let mut state = AppState::new(&dir).with_auth(auth);
    if let Some(dist) = &ui_dist {
        state = state.with_ui_dist(dist);
    }
    let state = Arc::new(state);
    let local_port = bound.local_port;
    let url = format!("http://{host}:{local_port}");
    let ready_url = url.clone();
    let ready_json = json;
    let served = xpst_api::serve_with(
        state,
        bound,
        move |_port| {
            let mut stderr = std::io::stderr();
            uvicorn_line(
                &mut stderr,
                "INFO",
                &format!("Uvicorn running on {ready_url} (Press CTRL+C to quit)"),
            );
            let mut stdout = std::io::stdout();
            if ready_json {
                let _ = server_launch::write_ui_ready_json(&mut stdout, &ready_url, pid, ui_built);
            } else {
                let _ = write!(stdout, "{}", server_launch::ui_ready_text(&ready_url, pid));
            }
            let _ = stdout.flush();
        },
        |peer, request_line, status| {
            access_line(
                &mut std::io::stdout(),
                &peer.to_string(),
                request_line,
                status,
            );
        },
    );

    match served {
        Ok(signal) => {
            uvicorn_line(err, "INFO", "Shutting down");
            uvicorn_line(err, "INFO", "Waiting for application shutdown.");
            uvicorn_line(err, "INFO", "Application shutdown complete.");
            uvicorn_line(err, "INFO", &format!("Finished server process [{pid}]"));
            // `serve_ui` runs `uvicorn.Server.run` directly, so the interrupt
            // escapes into Click: `Aborted!` on stderr and exit 1. SIGTERM is
            // re-raised by `capture_signals` and kills the process (143).
            if signal == 15 {
                128 + 15
            } else {
                // Click's `Abort` handler prints this line; the browser launch
                // (`webbrowser.open`) has no Rust equivalent, which is a
                // recorded deviation, not a silent one. The blank line before
                // it is Click's own: `echo()` writes `Aborted!\n` and the
                // stream's line buffering leaves the separator behind.
                let _ = writeln!(err, "\nAborted!");
                exit::GENERAL
            }
        }
        Err(error) => {
            uvicorn_line(err, "ERROR", &error.to_string());
            exit::GENERAL
        }
    }
}

/// Ensure the dashboard API token exists, reporting whether this run created it
/// and how many credentials the server accepts.
///
/// `accepted_tokens` is the persisted token plus the environment overrides plus
/// the per-launch token; the count is what Python logs, so it is computed from
/// the same set the auth rule was built from.
fn ensure_token(dir: &std::path::Path, extra: usize) -> (bool, usize, Option<String>) {
    let store = CredentialStore::new(dir);
    let existed = store
        .retrieve(API_TOKEN_KEY)
        .is_some_and(|token| !token.is_empty());
    // The token this run will actually accept. `ensure_api_token` returns the
    // stored token, or a freshly generated one it could not persist; either way
    // it is the value the auth rule must carry, so it is returned rather than
    // re-read from the store (a re-read is `None` on the unpersisted path, which
    // is how the server came to log "0 credential(s) accepted" and then 401
    // every mutation).
    let token = ensure_api_token(dir);
    let mut accepted = env_tokens().len() + extra;
    if token.is_some() {
        accepted += 1;
    }
    // `ensure_api_token` logs "Dashboard API token ready" only when it had to
    // create the token, so the caller needs "created", not "existed".
    (!existed, accepted, token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_spellings_match_pythons_list() {
        for host in ["127.0.0.1", "localhost", "::1", " LOCALHOST "] {
            assert!(is_loopback(host), "{host} should be loopback");
        }
        for host in ["0.0.0.0", "192.0.2.10", "::", ""] {
            assert!(!is_loopback(host), "{host} should not be loopback");
        }
    }

    #[test]
    fn the_uvicorn_level_prefix_is_padded_to_eight() {
        let mut out: Vec<u8> = Vec::new();
        uvicorn_line(&mut out, "INFO", "Started server process [1]");
        uvicorn_line(&mut out, "ERROR", "boom");
        // `levelprefix` is `levelname + ":" + " " * (8 - len)` — nine cells —
        // and the format string adds one more space before the message.
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "INFO:     Started server process [1]\nERROR:    boom\n"
        );
    }

    #[test]
    fn the_access_line_is_uvicorns_shape() {
        let mut out: Vec<u8> = Vec::new();
        access_line(&mut out, "127.0.0.1:37704", "GET /health HTTP/1.1", 200);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "INFO:     127.0.0.1:37704 - \"GET /health HTTP/1.1\" 200 OK\n"
        );
    }

    #[test]
    fn a_port_outside_u16_is_refused_with_the_requested_text() {
        // Python's `sock.bind` raises `OverflowError` for these; the banner
        // still prints the value Click converted, so the text is kept.
        assert_eq!(port_of("70000"), Err("70000".to_string()));
        assert_eq!(port_of("65536"), Err("65536".to_string()));
        assert_eq!(port_of("-1"), Err("-1".to_string()));
        // `--port 0` is a real request for an ephemeral port.
        assert_eq!(port_of("0"), Ok(0));
        assert_eq!(port_of("8080"), Ok(8080));
        assert_eq!(port_of("65535"), Ok(65535));
        // Click canonicalises before the socket sees it.
        assert_eq!(port_of("0900"), Ok(900));
    }

    #[test]
    fn the_banner_prints_the_requested_port_whether_or_not_it_binds() {
        assert_eq!(banner_port(&Ok(8080)), "8080");
        assert_eq!(banner_port(&Err("70000".to_string())), "70000");
    }

    #[test]
    fn the_overflow_line_is_pythons_bare_exception_line() {
        let mut out: Vec<u8> = Vec::new();
        overflow_line(&mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "OverflowError: bind(): port must be 0-65535.\n"
        );
    }
}
