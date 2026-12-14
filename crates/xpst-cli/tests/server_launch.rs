//! Two-engine parity for the two commands that run the dashboard server.
//!
//! `dashboard` and `ui` are long-running servers, so a one-shot stdout compare
//! cannot prove parity. This is a **process harness**: each scenario in
//! `fixtures/server_launch.json` was produced by *running* the shipped Python
//! command (`xtask/scripts/capture_server_launch.py`, removed with the parity
//! harness in M0.2) — spawn, wait for the port to accept, probe the routes it
//! names, send the scenario's signal, record the exit code, stdout and stderr.
//! This test replays the same scenario against the Rust binary and requires the
//! same answer.
//!
//! What is compared, per scenario:
//!
//! * whether the socket accepted a connection at all;
//! * the exit code a shell would see (a process killed by a signal reports
//!   `128 + signum`, which is what `Popen.returncode` is turned into);
//! * stdout and stderr, byte for byte, after the machine-specific masks
//!   (log stamp, pid, peer port, the port the harness picked, the profile path);
//! * every probed route's status and body digest.
//!
//! The fixture is frozen now that the capture script is gone; there is no
//! regeneration path until the Python engine is deleted at M3.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

const FIXTURE: &str = include_str!("fixtures/server_launch.json");

/// The fixture's scenario count. A loop over an emptied array asserts nothing,
/// so the count is pinned here as well as in the capture script (removed with
/// the parity harness in M0.2).
const EXPECTED_SCENARIOS: usize = 21;

/// How long to wait for the socket to accept before giving up.
const LISTEN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for the process to exit after the signal.
const EXIT_TIMEOUT: Duration = Duration::from_secs(25);

fn document() -> Value {
    serde_json::from_str(FIXTURE).expect("fixture is valid JSON")
}

fn scenarios(document: &Value) -> &Vec<Value> {
    let scenarios = document
        .get("scenarios")
        .and_then(Value::as_array)
        .expect("fixture has a scenarios array");
    assert_eq!(
        scenarios.len(),
        EXPECTED_SCENARIOS,
        "the fixture holds {} scenarios, not {EXPECTED_SCENARIOS}: the capture wrote an \
         empty or partial collection",
        scenarios.len()
    );
    assert_eq!(
        document["scenario_count"].as_u64().unwrap_or(0) as usize,
        EXPECTED_SCENARIOS,
        "scenario_count disagrees with the checked-in scenarios"
    );
    scenarios
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_xpst")
}

/// The scratch profile both engines are pointed at.
///
/// The capture script used the same fixed path (`PROFILE_PATH`): a random name
/// would appear in the "Created default config at" line and every scenario
/// would differ for a reason that has nothing to do with the engine. It is
/// short enough that Rich does not wrap it (a wrapped path cannot be masked as
/// one token), and it lives under `/tmp` rather than the caller's `TMPDIR` so
/// the fixture carries no home directory.
const PROFILE_PATH: &str = "/tmp/xpst-sl";

/// The scratch profile, wiped, so both engines see the identical directory.
///
/// The path is fixed (the fixture's masks depend on it), so two `cargo test`
/// runs of this binary — a workspace run and a single-crate re-run, or two
/// lanes — would otherwise share it and wipe each other's seeded profile
/// mid-scenario. That shows up as a `ui_with_build` body mismatch (the seeded
/// `index.html` vanished, so the fallback page was served) and as spurious
/// stderr diffs, and it is a flake rather than a behaviour change. The caller
/// holds [`profile_lock`] for the whole scenario, so only one run uses the
/// directory at a time.
fn fresh_profile() -> PathBuf {
    let dir = PathBuf::from(PROFILE_PATH);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch profile");
    dir
}

/// An exclusive lock on the scratch profile, held for one scenario.
///
/// `flock` on a sibling file, not on the profile directory: the directory is
/// deleted and recreated between scenarios, and a lock on a deleted inode
/// protects nothing. The lock file lives beside it and is never removed, so
/// every run locks the same inode. Released when the guard drops (including on
/// panic), so a failed scenario cannot wedge the next run.
struct ProfileLock {
    _file: std::fs::File,
}

fn profile_lock() -> ProfileLock {
    let path = PathBuf::from(format!("{PROFILE_PATH}.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .expect("open the profile lock");
    #[cfg(unix)]
    {
        use std::os::unix::io::AsFd;
        // Blocking: a concurrent run waits its turn rather than failing.
        rustix::fs::flock(file.as_fd(), rustix::fs::FlockOperation::LockExclusive)
            .expect("lock the scratch profile");
    }
    ProfileLock { _file: file }
}

/// A TCP port that was free at the moment of asking.
fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind a probe port");
    listener.local_addr().expect("probe port").port()
}

fn seed(profile: &Path, scenario: &Value) {
    if let Some(files) = scenario.get("seed").and_then(Value::as_object) {
        for (relative, content) in files {
            let path = profile.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("seed directory");
            }
            std::fs::write(&path, content.as_str().expect("seed is text")).expect("seed file");
        }
    }
    if let Some(dirs) = scenario.get("seed_dirs").and_then(Value::as_array) {
        for relative in dirs {
            std::fs::create_dir_all(profile.join(relative.as_str().expect("dir is text")))
                .expect("seed directory");
        }
    }
}

/// The environment both engines run under, whatever the caller inherited.
fn pinned_env() -> Vec<(String, String)> {
    [
        ("TZ", "UTC"),
        ("LC_ALL", "C"),
        ("LANG", "C"),
        ("PYTHONHASHSEED", "0"),
        ("PYTHONUNBUFFERED", "1"),
        ("NO_COLOR", "1"),
        ("TERM", "dumb"),
        ("COLUMNS", "80"),
        ("XPST_DISABLE_AUTH_WARM", "1"),
    ]
    .iter()
    .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
    .collect()
}

/// Collapse a Python traceback to the exception line it ends with.
///
/// A traceback's frames name `asyncio`, `uvicorn` and the interpreter's own
/// install path — a property of the Python installation, not of the engine, and
/// a compiled engine has no equivalent of them. The contract is the exception
/// line (what a script greps for) plus everything logged before it, so a
/// scenario that expects a traceback compares those and records the frames as
/// the ledger's named deviation.
fn contract_stderr(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let Some(start) = lines
        .iter()
        .position(|line| line.starts_with("ERROR:    Traceback"))
    else {
        return text.to_string();
    };
    let end = lines[start..]
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map_or(start, |offset| start + offset);
    // The exception line is the last non-empty line of the traceback; the
    // frames between the `ERROR:` header and it are the deviation.
    let mut collapsed: Vec<&str> = lines[..start].to_vec();
    collapsed.push(lines[end]);
    collapsed.extend_from_slice(&lines[end + 1..]);
    collapsed.join("\n")
}

/// Replace every machine-specific value with its placeholder.
///
/// The same masks the capture script applied, in the same order: the profile
/// path (and its basename, and the wrapped continuation), the log stamp, the
/// pids, the peer port, the port the harness picked.
fn mask(text: &str, port: u16, profile: &Path) -> String {
    let root = profile.display().to_string();
    let mut text = text.replace(&root, "<PROFILE>");
    if let Some(name) = profile.file_name().and_then(|name| name.to_str()) {
        text = text.replace(name, "<PROFILE>");
    }
    text = collapse_wrapped_profile(&text);
    text = mask_stamps(&text);
    text = mask_pids(&text);
    text = mask_json_pid(&text);
    text = mask_peer_ports(&text);
    text = text.replace(&format!(":{port}"), ":PORT");
    text = text.replace(&format!("', {port})"), "', PORT)");
    // A port the scenario asked for by name (an out-of-range one, or one the
    // env var supplied) is a property of the scenario, not of the machine, so
    // it masks to the same placeholder the harness port uses.
    for named in NAMED_PORTS {
        text = text.replace(&format!(":{named}"), ":PORT");
        text = text.replace(&format!("', {named})"), "', PORT)");
    }
    // A usage error names the program: Click prints `python -m xpst` because the
    // harness runs the engine as a module, the Rust binary prints `xpst`. That
    // is the ledger's recorded usage-error deviation, so both mask to `xpst`.
    text = text.replace("python -m xpst", "xpst");
    text
}

/// `\n +<PROFILE>/config.yaml +` → ` <PROFILE>/config.yaml`.
fn collapse_wrapped_profile(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("\n") {
        let (line, tail) = rest.split_at(index + 1);
        let trimmed = tail.trim_start_matches(' ');
        if tail.len() != trimmed.len() && trimmed.starts_with("<PROFILE>/config.yaml") {
            // Drop the newline and the gutter; keep one space.
            out.push_str(line.trim_end_matches('\n'));
            out.push(' ');
            let after = trimmed
                .strip_prefix("<PROFILE>/config.yaml")
                .unwrap_or(trimmed);
            rest = after.trim_start_matches(' ');
            continue;
        }
        out.push_str(line);
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// The level names `RichHandler` renders, padded to eight cells.
const LEVELS: &[&str] = &["INFO", "WARNING", "ERROR", "DEBUG", "CRITICAL"];

/// Ports a scenario names itself (an out-of-range `--port`, or one supplied by
/// `XPST_DASHBOARD_PORT`). They are part of the scenario, not of the machine,
/// so they mask to the same `:PORT` placeholder the harness's own port does.
/// `u32` because two of them are deliberately outside `u16`.
const NAMED_PORTS: [u32; 3] = [70000, 65536, 18099];

/// `[MM/DD/YY HH:MM:SS]` at the start of a line → `[STAMP]`.
///
/// The stamp is 19 bytes (`[` at 0, `/` at 3 and 6, a space at 9, `:` at 12
/// and 15, `]` at 18). A record logged in a *later* second carries its own
/// stamp, so the mask has to run on every line, not only the first.
fn mask_stamps(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let bytes = line.as_bytes();
            let is_stamp = bytes.len() >= 19
                && bytes[0] == b'['
                && bytes[3] == b'/'
                && bytes[6] == b'/'
                && bytes[9] == b' '
                && bytes[12] == b':'
                && bytes[15] == b':'
                && bytes[18] == b']'
                && bytes[1..3].iter().all(u8::is_ascii_digit)
                && bytes[4..6].iter().all(u8::is_ascii_digit);
            // `omit_repeated_times`: a record logged in the same second as the
            // previous one renders 19 blanks instead of the stamp. Whether two
            // records land in the same second is a property of the machine's
            // speed, not of the engine, so both forms mask to `[STAMP]`.
            let is_omitted = bytes.len() >= 28
                && bytes[..20].iter().all(|byte| *byte == b' ')
                && LEVELS.iter().any(|level| {
                    // The level is padded to eight cells, then one space.
                    bytes[20..].starts_with(level.as_bytes())
                        && bytes[20 + level.len()..28].iter().all(|byte| *byte == b' ')
                });
            if is_stamp {
                format!("[STAMP]{}", &line[19..])
            } else if is_omitted {
                // Keep the level and its padding: only the time column is
                // machine-dependent, and the level column is part of the
                // layout the comparison is about.
                format!("[STAMP] {}", &line[20..])
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `[<digits>]` → `[PID]`.
fn mask_pids(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '[' {
            let mut end = index + 1;
            while end < chars.len() && chars[end].is_ascii_digit() {
                end += 1;
            }
            if end > index + 1 && end < chars.len() && chars[end] == ']' {
                out.push_str("[PID]");
                index = end + 1;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// `"pid": <digits>` → `"pid": PID` (the readiness payload).
fn mask_json_pid(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("\"pid\": ") {
        let (head, tail) = rest.split_at(index + "\"pid\": ".len());
        out.push_str(head);
        let digits = tail.chars().take_while(char::is_ascii_digit).count();
        out.push_str("PID");
        rest = &tail[digits..];
    }
    out.push_str(rest);
    out
}

/// `127.0.0.1:<digits>` → `127.0.0.1:CLIENT`.
fn mask_peer_ports(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("127.0.0.1:") {
        let (head, tail) = rest.split_at(index + "127.0.0.1:".len());
        out.push_str(head);
        let digits = tail.chars().take_while(char::is_ascii_digit).count();
        if digits > 0 {
            out.push_str("CLIENT");
            rest = &tail[digits..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// One probe result.
struct Probe {
    path: String,
    status: Option<u16>,
    sha256: Option<String>,
}

/// One GET, recorded as status + body digest.
fn probe(host: &str, port: u16, path: &str) -> Probe {
    let address: SocketAddr = format!("{host}:{port}").parse().expect("probe address");
    let mut stream = match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
        Ok(stream) => stream,
        Err(error) => {
            return Probe {
                path: path.to_string(),
                status: None,
                sha256: Some(error.to_string()),
            }
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return Probe {
            path: path.to_string(),
            status: None,
            sha256: Some("write failed".to_string()),
        };
    }
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).to_string();
    let status = text
        .split("\r\n")
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    let body = match text.split_once("\r\n\r\n") {
        Some((_, body)) => body.to_string(),
        None => String::new(),
    };
    Probe {
        path: path.to_string(),
        status,
        sha256: Some(hex(&Sha256::digest(body.as_bytes()))),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What one engine did for one scenario.
struct Outcome {
    listening: bool,
    exit_code: i32,
    stdout: String,
    stderr: String,
    bodies: Vec<Probe>,
}

/// Run one scenario against the Rust binary.
fn run_scenario(scenario: &Value) -> Outcome {
    let _lock = profile_lock();
    let profile = fresh_profile();
    seed(&profile, scenario);
    let port = free_port();
    let host = scenario
        .get("connect_host")
        .and_then(Value::as_str)
        .unwrap_or("127.0.0.1")
        .to_string();
    let hold_port = scenario
        .get("hold_port")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut argv: Vec<String> = scenario["argv"]
        .as_array()
        .expect("argv is an array")
        .iter()
        .map(|item| item.as_str().expect("argv entry is text").to_string())
        .collect();
    // `port_arg` pins the value the command is given (an out-of-range port, or
    // 0 for an ephemeral bind); `omit_port` leaves the flag off entirely so the
    // declared `envvar`/default decides; otherwise the harness picks a free one.
    let port_arg = scenario.get("port_arg").and_then(Value::as_i64);
    let omit_port = scenario
        .get("omit_port")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !omit_port {
        argv.push("--port".to_string());
        argv.push(port_arg.map_or_else(|| port.to_string(), |value| value.to_string()));
    }
    // The port to probe: the harness's own, unless the scenario names one.
    let connect_port = scenario
        .get("connect_port")
        .and_then(Value::as_u64)
        .map_or(port, |value| value as u16);
    let wait_mode = scenario
        .get("wait_mode")
        .and_then(Value::as_str)
        .unwrap_or("port");
    // A scenario that relies on a fixed port (the declared default) refuses to
    // run when something else already holds it, rather than recording a bind
    // failure and calling it parity.
    if let Some(required) = scenario.get("require_free_port").and_then(Value::as_u64) {
        let probe = TcpListener::bind(("127.0.0.1", required as u16)).unwrap_or_else(|error| {
            panic!(
                "scenario {} needs port {required} free: {error}",
                scenario["name"].as_str().unwrap_or("?")
            )
        });
        drop(probe);
    }

    let mut command = Command::new(binary());
    command
        .args(&argv)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("HOME", &profile)
        .env("XPST_CONFIG_DIR", &profile)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The capture strips inherited `XPST_*` overrides so the fixture is
    // machine-independent; the replay must do the same.
    for (name, _) in std::env::vars() {
        if name.starts_with("XPST_") {
            command.env_remove(&name);
        }
    }
    command.env("XPST_CONFIG_DIR", &profile);
    for (name, value) in pinned_env() {
        command.env(name, value);
    }
    if let Some(extra) = scenario.get("env").and_then(Value::as_object) {
        for (name, value) in extra {
            let text = value
                .as_str()
                .expect("env value is text")
                .replace("<PROFILE>", &profile.display().to_string())
                .replace("<PORT>", &port.to_string());
            command.env(name, text);
        }
    }

    // A scenario may hold the port itself, to prove the bind-failure path.
    let holder = hold_port.then(|| TcpListener::bind(("127.0.0.1", port)).expect("hold the port"));

    let mut child = command.spawn().expect("the rust binary runs");

    // `port` waits for the socket, `exit` waits for the process to fail on its
    // own (a bind refusal), `ready` waits for the readiness line on stdout (an
    // ephemeral bind, whose port is only known from that line).
    //
    // `ready` reads the pipe rather than sleeping: a fixed sleep is a race on a
    // slow runner, and losing it signals the engine mid-startup, which records
    // Click's interrupt path instead of the readiness line.
    let mut ready_line = String::new();
    let listening = if wait_mode == "port" {
        wait_for_port(host.as_str(), connect_port, &mut child)
    } else {
        let deadline = Instant::now() + LISTEN_TIMEOUT;
        if wait_mode == "exit" {
            while Instant::now() < deadline {
                match child.try_wait().expect("poll the child") {
                    Some(_) => break,
                    None => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        } else {
            ready_line = wait_for_ready_line(&mut child, deadline);
        }
        false
    };

    let bodies: Vec<Probe> = scenario
        .get("probes")
        .and_then(Value::as_array)
        .map(|paths| {
            paths
                .iter()
                .map(|path| {
                    probe(
                        &host,
                        connect_port,
                        path.as_str().expect("probe path is text"),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    // Give the access log a moment to flush before the signal. A scenario that
    // signals *on accept* skips it: the point of `settle_ms: 0` is to send the
    // signal in the same instant the socket starts accepting, which is the
    // window a handler installed after the bind would miss.
    let settle = scenario
        .get("settle_ms")
        .and_then(Value::as_u64)
        .unwrap_or(300);
    if settle > 0 {
        std::thread::sleep(Duration::from_millis(settle));
    }

    let signalled = if child.try_wait().expect("poll the child").is_none() {
        let name = scenario
            .get("signal")
            .and_then(Value::as_str)
            .unwrap_or("SIGINT");
        signal(&child, name);
        Some(name.to_string())
    } else {
        None
    };
    let _ = signalled;

    let output = wait_with_timeout(child, EXIT_TIMEOUT);
    drop(holder);

    let code = output.0;
    // The line consumed while waiting is the first line of stdout.
    let mut raw_stdout = ready_line.into_bytes();
    raw_stdout.extend_from_slice(&output.1);
    let stdout = mask(&String::from_utf8_lossy(&raw_stdout), port, &profile);
    let raw_stderr = String::from_utf8_lossy(&output.2).to_string();
    // A scenario that expects a traceback compares the exception line, not the
    // frames (see `contract_stderr`).
    let stderr_text = if scenario
        .get("traceback")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        contract_stderr(&raw_stderr)
    } else {
        raw_stderr
    };
    let stderr = mask(&stderr_text, port, &profile);
    let _ = std::fs::remove_dir_all(&profile);

    Outcome {
        listening,
        exit_code: code,
        stdout,
        stderr,
        bodies,
    }
}

/// Read stdout until the readiness line arrives; return it.
///
/// The line is consumed from the pipe, so the caller prepends it to the rest of
/// stdout. A process that exits first returns whatever it wrote.
fn wait_for_ready_line(child: &mut std::process::Child, deadline: Instant) -> String {
    use std::io::{BufRead, BufReader};
    let Some(pipe) = child.stdout.take() else {
        return String::new();
    };
    let mut reader = BufReader::new(pipe);
    let mut line = String::new();
    while Instant::now() < deadline {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if line.trim_start().starts_with('{') {
                    // Put the pipe back so the rest of stdout is still read.
                    child.stdout = Some(reader.into_inner());
                    return line;
                }
            }
        }
    }
    child.stdout = Some(reader.into_inner());
    String::new()
}

/// Wait for the socket to accept, or for the child to exit.
fn wait_for_port(host: &str, port: u16, child: &mut std::process::Child) -> bool {
    let address: SocketAddr = format!("{host}:{port}").parse().expect("probe address");
    let deadline = Instant::now() + LISTEN_TIMEOUT;
    while Instant::now() < deadline {
        if child.try_wait().expect("poll the child").is_some() {
            return false;
        }
        if TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Send the scenario's signal to the child.
#[cfg(unix)]
fn signal(child: &std::process::Child, name: &str) {
    let number = match name {
        "SIGTERM" => 15,
        _ => 2,
    };
    let _ = Command::new("kill")
        .arg(format!("-{number}"))
        .arg(child.id().to_string())
        .status();
}

#[cfg(not(unix))]
fn signal(child: &std::process::Child, _name: &str) {
    let _ = Command::new("taskkill")
        .args(["/PID", &child.id().to_string()])
        .status();
}

/// Wait for the child, killing it if it outlives the timeout.
///
/// Returns `(shell exit code, stdout, stderr)`. A process killed by a signal
/// reports `128 + signum` to a shell, which is what the fixture records.
fn wait_with_timeout(mut child: std::process::Child, timeout: Duration) -> (i32, Vec<u8>, Vec<u8>) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().expect("poll the child") {
            Some(status) => {
                let code = match status.code() {
                    Some(code) => code,
                    #[cfg(unix)]
                    None => {
                        use std::os::unix::process::ExitStatusExt;
                        128 + status.signal().unwrap_or(0)
                    }
                    #[cfg(not(unix))]
                    None => -1,
                };
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = pipe.read_to_end(&mut stdout);
                }
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_end(&mut stderr);
                }
                return (code, stdout, stderr);
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return (-1, Vec::new(), b"<<TIMEOUT>>".to_vec());
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// The fixture is a Linux capture, and two of its properties are Linux-only:
///
/// * a process killed by a signal reports `128 + signum` to a shell, which is
///   what `dashboard_sigterm`/`ui_sigterm` record. Windows has no SIGTERM —
///   `TerminateProcess` reports 1 — so the same scenario answers differently
///   there for a reason that is the OS's, not the engine's.
/// * `dashboard_non_loopback_host` binds `127.0.0.2`, which Linux routes to
///   loopback by default and macOS does not.
///
/// The Rust CI job runs on `ubuntu-latest`, so Linux is the gate. A developer
/// on another OS gets the coverage test (which is portable) and an explicit
/// skip rather than a red suite that says nothing about the engine.
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the fixture records POSIX signal exit codes and binds 127.0.0.2; both are Linux-only"
)]
#[test]
fn every_scenario_matches_the_python_engine() {
    let document = document();
    let scenarios = scenarios(&document);
    let mut failures: Vec<String> = Vec::new();

    for scenario in scenarios {
        let name = scenario["name"].as_str().expect("scenario name");
        let expected = scenario;
        let actual = run_scenario(scenario);

        let want_listening = expected["listening"].as_bool().unwrap_or(false);
        if want_listening != actual.listening {
            failures.push(format!(
                "{name}: listening python={want_listening} rust={}",
                actual.listening
            ));
        }
        let want_exit = expected["exit_code"].as_i64().unwrap_or(-1) as i32;
        if want_exit != actual.exit_code {
            failures.push(format!(
                "{name}: exit python={want_exit} rust={}",
                actual.exit_code
            ));
        }
        for (field, want, got) in [
            (
                "stdout",
                expected["stdout"].as_str().unwrap_or_default(),
                actual.stdout.as_str(),
            ),
            (
                "stderr",
                expected["stderr"].as_str().unwrap_or_default(),
                actual.stderr.as_str(),
            ),
        ] {
            if want != got {
                failures.push(format!(
                    "{name}: {field} differs\n--- python ---\n{want}\n--- rust ---\n{got}"
                ));
            }
        }
        let want_bodies = expected["bodies"].as_array().cloned().unwrap_or_default();
        if want_bodies.len() != actual.bodies.len() {
            failures.push(format!(
                "{name}: probed {} routes, the fixture records {}",
                actual.bodies.len(),
                want_bodies.len()
            ));
        }
        for (want, got) in want_bodies.iter().zip(actual.bodies.iter()) {
            let want_status = want["status"].as_u64().map(|code| code as u16);
            let want_sha = want["sha256"].as_str().map(str::to_string);
            if want_status != got.status || want_sha != got.sha256 {
                failures.push(format!(
                    "{name}: body {} python={want_status:?}/{:?} rust={:?}/{:?}",
                    got.path,
                    want_sha.as_deref().map(|sha| &sha[..12.min(sha.len())]),
                    got.status,
                    got.sha256.as_deref().map(|sha| &sha[..12.min(sha.len())])
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "{} of {} scenarios differ from the Python engine:\n\n{}",
        failures.len(),
        scenarios.len(),
        failures.join("\n\n")
    );
}

#[test]
fn the_fixture_covers_both_commands_and_both_signals() {
    // A fixture that lost a command or a signal would still pass the loop
    // above, so the coverage is asserted separately.
    let document = document();
    let scenarios = scenarios(&document);
    let names: Vec<&str> = scenarios
        .iter()
        .map(|scenario| scenario["name"].as_str().unwrap_or_default())
        .collect();
    for required in [
        "dashboard_sigint",
        "dashboard_sigterm",
        "dashboard_port_taken",
        "dashboard_port_out_of_range",
        "dashboard_env_port",
        "dashboard_env_port_invalid",
        "dashboard_env_port_empty",
        "dashboard_env_port_overridden",
        "dashboard_env_port_out_of_range",
        "ui_sigint",
        "ui_json_sigint",
        "ui_sigterm",
        "ui_with_build",
        "ui_port_out_of_range",
        "ui_port_zero",
    ] {
        assert!(
            names.contains(&required),
            "the fixture lost the `{required}` scenario"
        );
    }
    let commands: Vec<&str> = scenarios
        .iter()
        .filter_map(|scenario| scenario["argv"][0].as_str())
        .collect();
    assert!(commands.contains(&"dashboard"), "no dashboard scenario");
    assert!(commands.contains(&"ui"), "no ui scenario");
    let signals: Vec<&str> = scenarios
        .iter()
        .filter_map(|scenario| scenario["signal"].as_str())
        .collect();
    assert!(signals.contains(&"SIGINT"), "no SIGINT scenario");
    assert!(signals.contains(&"SIGTERM"), "no SIGTERM scenario");
}
