//! Two-engine parity for the local, offline surface.
//!
//! Each scenario in `fixtures/local_surface.json` was produced by *running* the
//! shipped Python CLI against a scratch profile
//! (`xtask/scripts/capture_local_surface.py`). This test replays the same seed
//! files and arguments against the Rust binary and requires the same exit code
//! and the same parsed `--json` payload.
//!
//! Why a subprocess instead of an in-process call: the engine resolves its
//! profile from `XPST_CONFIG_DIR`/`HOME`, and a test process cannot set those
//! safely while other tests run in parallel. Running the real binary also
//! exercises the argument parsing and the first-run config materialization that
//! an in-process call would skip.
//!
//! Regenerate the fixture with:
//!
//! ```text
//! PYTHONPATH=src XPST_PYTHON=<venv>/bin/python python xtask/scripts/capture_local_surface.py
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const FIXTURE: &str = include_str!("fixtures/local_surface.json");

/// The fixture's scenario count. A loop over an emptied array asserts nothing,
/// so the count is pinned here as well as in the capture script.
const EXPECTED_SCENARIOS: usize = 337;

/// The environment both engines are run under, whatever the caller inherited.
///
/// The capture script pins the same block (`PINNED_ENV` in
/// `xtask/scripts/capture_local_surface.py`) and records it in the fixture, so
/// a capture and a replay cannot disagree about the environment. A scenario's
/// own `env` is applied after these and therefore overrides them.
const PINNED_ENV: &[(&str, &str)] = &[
    // `ScheduleManager._tz` is `local_zone()`, which reads TZ first, so an
    // entry with no `timezone` field renders in the machine zone.
    ("TZ", "UTC"),
    // rich's log stamp is `[%x %X]`; a locale that Python adopted would change
    // it, and stderr is part of a mismatch report.
    ("LC_ALL", "C"),
    ("LANG", "C"),
    // A payload that serialises a set would otherwise vary between runs.
    ("PYTHONHASHSEED", "0"),
];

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

struct Profile {
    dir: PathBuf,
}

/// The directory every scratch profile is created under.
///
/// `/tmp` when it exists, so the path length is the same on a CI runner and on
/// a developer box whose `TMPDIR` is a long per-profile path. A `text` row can
/// carry a wrapped path, and a different base length moves the wrap point.
fn profile_root() -> std::path::PathBuf {
    let pinned = std::path::Path::new("/tmp");
    if pinned.is_dir() {
        pinned.to_path_buf()
    } else {
        std::env::temp_dir()
    }
}

impl Profile {
    fn new(name: &str) -> Self {
        // The directory path is a FIXED LENGTH on purpose. A `text` row can
        // carry a wrapped path (the pidfile refusal names the lock file, and
        // Rich wraps it at 80 columns), so a profile whose path length differed
        // between the capture and the replay would move the wrap point and the
        // row would drift for a reason that has nothing to do with the engine.
        //
        // `std::env::temp_dir()` is NOT fixed length: it honours `TMPDIR`, which
        // is `/tmp` on a CI runner and a long per-profile path on a developer
        // box. So the base is pinned to `/tmp` when it exists (the capture
        // script does the same), and the name is `xpst-observe-` + 8 hex — the
        // same shape `tempfile.mkdtemp(prefix="xpst-observe-")` produces.
        let digest = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::process::id().hash(&mut hasher);
            name.hash(&mut hasher);
            hasher.finish()
        };
        let dir = profile_root().join(format!("xpst-observe-{:08x}", digest as u32));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch profile");
        Self { dir }
    }

    /// Seed a document the way the shipped `StateStore` writes it
    /// (`json.dump` defaults: `, ` / `: ` separators, no indent), so a row that
    /// records the file after the run compares the ENGINE's own bytes rather
    /// than a pretty-printed seed the engine would never produce.
    fn seed_json(&self, documents: &Value) {
        let Some(entries) = documents.as_object() else {
            return;
        };
        let root = self.dir.display().to_string();
        for (relative, document) in entries {
            let path = self.dir.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("seed directory");
            }
            let text = serde_json::to_string(document).expect("serialise the seed document");
            std::fs::write(&path, text.replace("PROFILE", &root)).expect("seed json file");
        }
    }

    fn seed(&self, seed: &Value) {
        let Some(files) = seed.as_object() else {
            return;
        };
        let root = self.dir.display().to_string();
        for (relative, content) in files {
            let path = self.dir.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("seed directory");
            }
            // `PROFILE` is the scratch profile itself, so a seeded config can
            // name a path inside it (a local source folder, a download
            // directory). The capture script substitutes it too.
            let text = content
                .as_str()
                .expect("seed is text")
                .replace("PROFILE", &root);
            std::fs::write(&path, text).expect("seed file");
        }
    }

    /// Seed a file whose bytes are not text (a still image's header), recorded
    /// as base64 so an image row is a real header read rather than a text file
    /// wearing a `.png` name.
    fn seed_binary(&self, files: &Value) {
        let Some(entries) = files.as_object() else {
            return;
        };
        for (relative, encoded) in entries {
            let path = self.dir.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("seed directory");
            }
            let bytes = base64_decode(encoded.as_str().expect("binary seed is text"));
            std::fs::write(&path, bytes).expect("seed binary file");
        }
    }

    /// Seed JSON credentials (a stored stream key, an app credential) with the
    /// same Fernet store the Python engine writes, so both engines read the same
    /// material.
    fn seed_credential_json(&self, credentials: &Value) {
        let Some(entries) = credentials.as_object() else {
            return;
        };
        let store = xpst_auth::credentials::CredentialStore::new(&self.dir);
        for (key, value) in entries {
            store.store_json(key, value).expect("seed JSON credential");
        }
    }

    /// Seed the encrypted credential store the way the capture script does, so a
    /// command that reads a stored secret sees the same value in both engines.
    fn seed_credentials(&self, credentials: &Value) {
        let Some(entries) = credentials.as_object() else {
            return;
        };
        let store = xpst_auth::credentials::CredentialStore::new(&self.dir);
        for (key, value) in entries {
            store
                .store(key, value.as_str().expect("credential is text"))
                .expect("seed credential");
        }
    }

    /// Mark seeded files executable (`executable` rows).
    ///
    /// The readiness and `media fetch` rows point the engine at a stub binary;
    /// a stub without the exec bit is reported as "Permission denied", which is
    /// a property of the harness rather than of the engine.
    fn mark_executable(&self, paths: &Value) {
        let Some(entries) = paths.as_array() else {
            return;
        };
        for relative in entries {
            let path = self
                .dir
                .join(relative.as_str().expect("executable path is text"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut mode = std::fs::metadata(&path)
                    .expect("seeded executable")
                    .permissions();
                mode.set_mode(mode.mode() | 0o755);
                std::fs::set_permissions(&path, mode).expect("mark executable");
            }
            #[cfg(not(unix))]
            let _ = path;
        }
    }

    /// Seed a SQLite store the way the capture script does (`sqlite` rows):
    /// the analytics ledger is a database, not a JSON file, so a scenario that
    /// pins `best-time` has to create it with the same statements.
    fn seed_sqlite(&self, databases: &Value) {
        let Some(entries) = databases.as_object() else {
            return;
        };
        for (relative, statements) in entries {
            let path = self.dir.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("seed sqlite directory");
            }
            let connection =
                rusqlite::Connection::open(&path).expect("open the seeded sqlite store");
            for statement in statements.as_array().expect("sqlite statements") {
                connection
                    .execute_batch(statement.as_str().expect("sqlite statement is text"))
                    .expect("seed sqlite statement");
            }
        }
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The profile directory both engines are pointed at.
///
/// A scenario may pin it to a subdirectory (`config_dir`): the config write
/// commands need that, because Python resolves `~/.xpst/config.yaml` from HOME
/// (and `config import` hardcodes it) while the Rust engine resolves
/// `XPST_CONFIG_DIR`. HOME=profile + XPST_CONFIG_DIR=profile/.xpst makes both
/// engines touch the same file.
fn config_dir_for(row: &Value, profile: &Profile) -> std::path::PathBuf {
    match row.get("config_dir").and_then(Value::as_str) {
        Some(suffix) if !suffix.is_empty() => profile.path().join(suffix),
        _ => profile.path().to_path_buf(),
    }
}

/// Remove a `RichHandler` log block from merged pty output.
///
/// A `tty` row has one stream, so the shipped engine's `setup_logging` block
/// arrives interleaved with the command's own lines. The Rust CLI has no
/// logging subsystem, so the block is a named divergence — but the command's
/// own output is still compared exactly, which means the block is removed
/// rather than the whole row masked. Mirrors `strip_log_block` in
/// `xtask/scripts/capture_local_surface.py`.
fn strip_log_block(text: &str) -> String {
    let gutter = " ".repeat(20);
    text.split('\n')
        .filter(|line| {
            !line.starts_with("[<TIME>]") && !(line.starts_with(&gutter) && !line.trim().is_empty())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remove a Rich table from merged pty output.
///
/// The shipped `run`/`backfill` text mode renders `_display_result`'s Rich table
/// (box borders, wrapped cells, an emoji status); the Rust CLI prints the same
/// facts as plain `  - platform: state` lines. The table is the named
/// divergence, so it is removed and the banner/verdict lines are still compared
/// exactly. Mirrors `strip_table` in `xtask/scripts/capture_local_surface.py`.
fn strip_table(text: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim_start();
        if matches!(
            trimmed.chars().next(),
            Some('┏' | '┡' | '└' | '┃' | '│' | '┌' | '├')
        ) {
            continue;
        }
        // The table's own header rows, and the Rust CLI's plain replacement
        // for the table (`  - platform: state` plus its indented error).
        if trimmed.ends_with(" - ❌ Failed") || trimmed.starts_with("Caption: ") {
            continue;
        }
        if trimmed.starts_with("- ") || line.starts_with("    ") {
            continue;
        }
        // The crash-recovery prompt `watch` prints before its first cycle
        // (`_check_crash_recovery` → `CrashRecoveryManager.check_and_recover`):
        // the warning line, the table (removed above), the blank line after it
        // and the `Retry incomplete uploads? …` question. The Rust CLI has no
        // crash-recovery subsystem, which is a named divergence.
        if trimmed.starts_with("⚠️  Found ") && trimmed.contains("incomplete upload(s)") {
            continue;
        }
        if trimmed.starts_with("Retry incomplete uploads?") {
            continue;
        }
        if trimmed == "Aborted!" {
            continue;
        }
        if trimmed.is_empty()
            && kept.last().is_some_and(|previous| {
                previous.starts_with("xPST - ") && previous.contains("watching every")
            })
        {
            continue;
        }
        // The shipped `watch` prints `Next check in …` after its cycle; the Rust
        // loop prints the same line, but the shipped engine's crash-recovery
        // prompt (removed above) consumed the cycle, so the row compares the
        // banner and the per-destination rows only.
        if trimmed.starts_with("Next check in ") {
            continue;
        }
        // The Rust CLI's plain per-result header (`<video_id>: <caption>`),
        // which stands where the shipped `_display_result` prints its table
        // title.
        if kept
            .last()
            .is_some_and(|previous| previous.starts_with("xPST - Checking"))
            && trimmed.contains(": ")
        {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n")
}

/// POSIX single-quote a word for `script -qec`'s shell.
fn shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// Everything one scenario needs to run the engine under test.
///
/// A struct rather than eight positional arguments: the last three are all
/// optional knobs (`cwd`, a pinned clock, a pty) and a positional call site
/// reads `None, None, false` with no clue which is which.
struct Invocation<'a> {
    binary: &'a str,
    profile: &'a Profile,
    argv: &'a [String],
    env: &'a [(String, String)],
    config_dir: &'a std::path::Path,
    cwd: Option<&'a Path>,
    row_clock: Option<&'a str>,
    tty: bool,
    timeout_s: Option<i64>,
}

fn run(invocation: Invocation<'_>) -> (i32, String, String) {
    let Invocation {
        binary,
        profile,
        argv,
        env,
        config_dir,
        cwd,
        row_clock,
        tty,
        timeout_s,
    } = invocation;
    let mut command = Command::new(binary);
    command.args(argv).env("XPST_CONFIG_DIR", config_dir);
    // A `cwd` scenario runs from the scratch profile so the config path in the
    // message is relative and therefore machine-independent.
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    // The capture strips inherited `XPST_*` overrides so the fixture is
    // machine-independent; the replay must do the same or a developer with
    // `XPST_X_AUTH_MODE` exported would see a spurious failure.
    for (name, _) in std::env::vars() {
        if name.starts_with("XPST_") {
            command.env_remove(&name);
        }
    }
    command.env("XPST_CONFIG_DIR", config_dir);
    // The pinned environment after the purge; the scenario's own `env` is
    // applied after and therefore wins.
    for (name, value) in PINNED_ENV {
        command.env(name, value);
    }
    for (name, value) in env {
        command.env(
            name,
            value.replace("PROFILE", &profile.path().display().to_string()),
        );
    }
    // A `window_clock` row pins both engines' clocks to the instant it was
    // captured at (`XPST_NOW_MS`, milliseconds since the epoch). Without it the
    // posting window is read off the runner's wall clock and the `deferral`
    // key's presence drifts with the hour — the defect this pin exists for.
    if let Some(instant) = row_clock {
        command.env("XPST_NOW_MS", instant);
    }
    if tty {
        // A `tty` row runs under a pseudo-terminal, because the engine auto-JSONs
        // whenever stdout is a pipe. `script -qec` allocates the pty and merges
        // stderr into it, so the row compares `stdout` only and `stderr` is
        // empty by construction — the same shape the capture records.
        let mut parts: Vec<String> = vec![binary.to_string()];
        parts.extend(argv.iter().cloned());
        let joined = parts
            .iter()
            .map(|part| shell_quote(part))
            .collect::<Vec<_>>()
            .join(" ");
        let mut scripted = Command::new("script");
        scripted.args(["-qec", &joined, "/dev/null"]);
        // `script` inherits the environment the caller built, so the pinned
        // block and the row's own `env` still apply.
        scripted.envs(command.get_envs().filter_map(|(name, value)| {
            value.map(|value| (name.to_os_string(), value.to_os_string()))
        }));
        if let Some(dir) = cwd {
            scripted.current_dir(dir);
        }
        // A `timeout_s` row is a LOOP (`watch` never exits): the harness kills
        // it after the budget and records what it printed, exactly as the
        // capture does.
        let output = match timeout_s {
            Some(seconds) => {
                let mut child = scripted
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .expect("the rust binary runs under a pty");
                let deadline =
                    std::time::Instant::now() + std::time::Duration::from_secs(seconds as u64);
                loop {
                    match child.try_wait().expect("poll the loop") {
                        Some(_) => break,
                        None if std::time::Instant::now() >= deadline => {
                            let _ = child.kill();
                            break;
                        }
                        None => std::thread::sleep(std::time::Duration::from_millis(50)),
                    }
                }
                child.wait_with_output().expect("collect the loop's output")
            }
            None => scripted.output().expect("the rust binary runs under a pty"),
        };
        // A pty translates `\n` to `\r\n`; that is the terminal's doing, not the
        // engine's output.
        let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
        return (output.status.code().unwrap_or(-1), stdout, String::new());
    }
    let output = command.output().expect("the rust binary runs");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

/// The scenario's extra environment, with `PROFILE` substituted.
fn env_for(row: &Value, profile: &Profile) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = row
        .get("env")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(name, value)| {
                    (
                        name.clone(),
                        value
                            .as_str()
                            .unwrap_or_default()
                            .replace("PROFILE", &profile.path().display().to_string()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if row.get("config_dir").and_then(Value::as_str).is_some() {
        env.push(("HOME".to_string(), profile.path().display().to_string()));
    }
    env
}

/// Replace the scratch profile's absolute path with `<PROFILE>` everywhere in a
/// payload, and blank the wall-clock fields the fixture masks.
fn normalize(
    value: &mut Value,
    profile: &Profile,
    mask: &[String],
    mask_findings: &[String],
    mask_checks: &[String],
    mask_lines: &[String],
) {
    let root = profile.path().display().to_string();
    walk(value, &root, mask, mask_findings, mask_checks, mask_lines);
}

/// The recursive half of [`normalize`]: the capture script applies every mask
/// at any depth, so a `checks` array nested under `readiness` is masked too.
fn walk(
    value: &mut Value,
    root: &str,
    mask: &[String],
    mask_findings: &[String],
    mask_checks: &[String],
    mask_lines: &[String],
) {
    match value {
        Value::String(text) => {
            if text.contains(root) {
                *text = text.replace(root, "<PROFILE>");
            }
            if !mask_lines.is_empty() {
                *text = mask_line_prefixes(text, mask_lines);
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| walk(item, root, mask, mask_findings, mask_checks, mask_lines)),
        Value::Object(map) => {
            for item in map.values_mut() {
                walk(item, root, mask, mask_findings, mask_checks, mask_lines);
            }
            for path in mask {
                if map.contains_key(path) {
                    map.insert(path.clone(), Value::String("<TS>".to_string()));
                }
            }
            // `mask_checks` names readiness checks whose answer is a property of
            // the machine rather than of the engine (the `python` row: a Rust
            // binary has no Python runtime to version). The row keeps its id,
            // label, ok, severity and action; only the message and details are
            // blanked, so a dropped or reordered row still fails.
            for key in ["checks", "blocking", "warnings"] {
                if let Some(Value::Array(items)) = map.get_mut(key) {
                    for item in items.iter_mut() {
                        let Value::Object(check) = item else { continue };
                        let matched = check
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| mask_checks.iter().any(|name| name == id));
                        if matched {
                            check.insert("message".to_string(), Value::String("<ENV>".to_string()));
                            check.insert("details".to_string(), Value::String("<ENV>".to_string()));
                        }
                    }
                }
            }
            // `mask_findings` names `kb doctor` findings whose answer depends on
            // the interpreter's installed packages (`dependencies`). The finding
            // is blanked and the severity count it contributed is decremented, so
            // every other finding and the remaining counts are still compared
            // exactly.
            if !mask_findings.is_empty() {
                let mut warnings = 0u64;
                let mut errors = 0u64;
                if let Some(Value::Array(items)) = map.get_mut("findings") {
                    for item in items.iter_mut() {
                        let Value::Object(finding) = item else {
                            continue;
                        };
                        let matched = finding
                            .get("check")
                            .and_then(Value::as_str)
                            .is_some_and(|check| mask_findings.iter().any(|name| name == check));
                        if !matched {
                            continue;
                        }
                        match finding.get("severity").and_then(Value::as_str) {
                            Some("warning") => warnings += 1,
                            Some("error") => errors += 1,
                            _ => {}
                        }
                        finding.insert("severity".to_string(), Value::String("<ENV>".to_string()));
                        finding.insert("message".to_string(), Value::String("<ENV>".to_string()));
                    }
                }
                for (key, count) in [("warning_count", warnings), ("error_count", errors)] {
                    if count > 0 {
                        let current = map.get(key).and_then(Value::as_u64).unwrap_or(0);
                        map.insert(key.to_string(), Value::from(current.saturating_sub(count)));
                    }
                }
            }
        }
        _ => {}
    }
}

/// Decode standard base64 (with padding), for the `binary` seed rows.
///
/// Dependency-free on purpose: the workspace has no base64 dev-dependency for
/// this crate, and a 20-line decoder is smaller than the dependency decision.
fn base64_decode(text: &str) -> Vec<u8> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        if byte == b'=' || byte.is_ascii_whitespace() {
            continue;
        }
        let Some(six) = value(byte) else {
            panic!("binary seed is not base64: {byte}");
        };
        buffer = (buffer << 6) | u32::from(six);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    out
}

/// FNV-1a 64-bit, the same digest `capture_local_surface.py` records.
///
/// Dependency-free on purpose: this is a regression guard, not a security
/// boundary, and adding a hashing crate to the workspace for a test would be a
/// dependency decision the card does not need.
fn fnv1a64(text: &str) -> String {
    let mut value: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        value ^= u64::from(*byte);
        value = value.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{value:016x}")
}

fn mask_for(row: &Value) -> Vec<String> {
    mask_list(row, "mask")
}

/// The string list a row records under `key` (`mask`, `mask_findings`,
/// `mask_checks`), or an empty list.
fn mask_list(row: &Value, key: &str) -> Vec<String> {
    row.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Replace the two wall-clock values a config-error row carries: the
/// `config.yaml.corrupt_<epoch>` backup name and the `[MM/DD/YY HH:MM:SS]` log
/// timestamp. The capture script does the same, so the row is reproducible.
fn normalize_clock(text: &str) -> String {
    let mut without_epoch = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        match rest.find("corrupt_") {
            Some(position) => {
                without_epoch.push_str(&rest[..position + "corrupt_".len()]);
                let tail = &rest[position + "corrupt_".len()..];
                let digits = tail.chars().take_while(|ch| ch.is_ascii_digit()).count();
                if digits > 0 {
                    without_epoch.push_str("<EPOCH>");
                }
                rest = &tail[digits..];
            }
            None => {
                without_epoch.push_str(rest);
                break;
            }
        }
    }

    let chars: Vec<char> = without_epoch.chars().collect();
    let mut out = String::with_capacity(without_epoch.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '[' && index + 19 <= chars.len() {
            let candidate: String = chars[index..index + 19].iter().collect();
            if is_log_stamp(&candidate) {
                out.push_str("[<TIME>]");
                index += 19;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// `[MM/DD/YY HH:MM:SS]` — `RichHandler`'s default `log_time_format`.
fn is_log_stamp(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    chars.len() == 19
        && chars[0] == '['
        && chars[18] == ']'
        && chars[1..3].iter().all(|ch| ch.is_ascii_digit())
        && chars[3] == '/'
        && chars[4..6].iter().all(|ch| ch.is_ascii_digit())
        && chars[6] == '/'
        && chars[7..9].iter().all(|ch| ch.is_ascii_digit())
        && chars[9] == ' '
        && chars[10..12].iter().all(|ch| ch.is_ascii_digit())
        && chars[12] == ':'
        && chars[13..15].iter().all(|ch| ch.is_ascii_digit())
        && chars[15] == ':'
        && chars[16..18].iter().all(|ch| ch.is_ascii_digit())
}

/// Windows renders a relative path with `\`; the fixture was captured with
/// `/`. The two are the same length, so the wrap is unaffected.
fn normalize_separators(text: &str) -> String {
    text.replace('\\', "/")
}

/// Compare the `backups/` files a corrupt-config run left behind.
fn assert_backups_match(row: &Value, profile: &Profile, scenario: &str) {
    let Some(expected) = row.get("backups").and_then(Value::as_array) else {
        return;
    };
    assert!(
        !expected.is_empty(),
        "scenario `{scenario}` records an empty backups list"
    );
    let relative = row
        .get("backup_dir")
        .and_then(Value::as_str)
        .unwrap_or("backups");
    let dir = profile.path().join(relative);
    let mut actual: Vec<(String, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            actual.push((
                normalize_clock(&entry.file_name().to_string_lossy()),
                std::fs::read_to_string(entry.path()).unwrap_or_default(),
            ));
        }
    }
    actual.sort();
    let want: Vec<(String, String)> = expected
        .iter()
        .map(|row| {
            (
                row["name"].as_str().unwrap_or_default().to_string(),
                row["content"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    assert_eq!(
        actual, want,
        "scenario `{scenario}`: the backup the engine wrote differs from the Python engine's"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for (index, entry) in std::fs::read_dir(&dir)
            .expect("backup directory")
            .flatten()
            .enumerate()
        {
            let mode = format!(
                "0o{:o}",
                entry.metadata().unwrap().permissions().mode() & 0o777
            );
            let want_mode = expected[index]["mode"].as_str().unwrap_or_default();
            assert_eq!(
                mode, want_mode,
                "scenario `{scenario}`: backup mode differs from the Python engine's"
            );
        }
    }
}

/// Replace the values `mask` names, wherever they appear.
///
/// A bare name (`checked_at`) is replaced at ANY depth — the doctor payload
/// carries it once per provider. A dotted name (`environment.network.detail`)
/// is a path, and a segment that is not a key selects the list element whose
/// `name` field matches it. Masked values become `"<TS>"`, so the rest of the
/// document is still compared byte for byte.
fn mask_payload(payload: &mut Value, mask: &[String]) {
    fn walk(value: &mut Value, keys: &[String]) {
        let Some((head, rest)) = keys.split_first() else {
            *value = Value::String("<TS>".to_string());
            return;
        };
        match value {
            Value::Object(map) => {
                if let Some(child) = map.get_mut(head) {
                    walk(child, rest);
                }
            }
            Value::Array(items) => {
                for item in items.iter_mut() {
                    if item.get("name").and_then(Value::as_str) == Some(head.as_str()) {
                        walk(item, rest);
                    }
                }
            }
            _ => {}
        }
    }

    fn replace(value: &mut Value, key: &str) {
        match value {
            Value::Object(map) => {
                for (name, child) in map.iter_mut() {
                    if name == key {
                        *child = Value::String("<TS>".to_string());
                    } else {
                        replace(child, key);
                    }
                }
            }
            Value::Array(items) => {
                for item in items.iter_mut() {
                    replace(item, key);
                }
            }
            _ => {}
        }
    }

    for entry in mask {
        if entry.contains('.') {
            let keys: Vec<String> = entry.split('.').map(str::to_string).collect();
            walk(payload, &keys);
        } else {
            replace(payload, entry);
        }
    }
}

/// Mask a `--json` payload and re-render it with Python's separators.
///
/// The re-render is asserted to reproduce the original bytes before masking, so
/// the comparison stays a byte comparison of the whole document (key order,
/// separators, number formatting) with only the named values replaced.
fn masked_stdout(text: &str, row: &Value) -> String {
    let mask = mask_for(row);
    let sections = mask_list(row, "mask_stdout_keys");
    let version = row
        .get("mask_engine_version")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if mask.is_empty() && sections.is_empty() && !version {
        return text.to_string();
    }
    // The shipped `run` prints an OFFLINE BANNER to stdout — even under
    // `--json` — when the connectivity probe fails, so the payload is the tail
    // of the stream rather than the whole of it. That banner is a fact about the
    // RUNNER, not about the engine, and the row pins the run's own verdict; so
    // the payload is taken from the last line and the banner is left in place
    // (the byte comparison above still covers it).
    let payload_text = text.trim().rsplit('\n').next().unwrap_or_default();
    let mut payload: Value = serde_json::from_str(payload_text)
        .unwrap_or_else(|error| panic!("stdout is not JSON ({error}):\n{text}"));
    let rendered = xpst_config::python_style_json(&xpst_cli::output::from_json(&payload))
        .expect("render the payload");
    assert_eq!(
        rendered, payload_text,
        "stdout is not `json.dumps` output; a masked byte case would be comparing a re-rendered \
         document"
    );
    mask_payload(&mut payload, &mask);
    if let Value::Object(map) = &mut payload {
        for key in &sections {
            if map.contains_key(key) {
                map.insert(key.clone(), Value::String("<ENV>".to_string()));
            }
        }
    }
    let mut masked = xpst_config::python_style_json(&xpst_cli::output::from_json(&payload))
        .expect("render the masked payload");
    if version {
        // The engine's own version literal, asked of the binary under test the
        // way the capture script asks the Python engine (`--version`).
        let output = std::process::Command::new(binary())
            .arg("--version")
            .output()
            .expect("run the binary for its version");
        let text = String::from_utf8_lossy(&output.stdout);
        let reported = text
            .trim()
            .rsplit(' ')
            .next()
            .unwrap_or_default()
            .to_string();
        masked = masked.replace(
            &serde_json::to_string(&reported).expect("serialise the version"),
            "\"<VERSION>\"",
        );
    }
    // The capture script's two mask paths differ in one byte: a row with `mask`
    // is re-rendered a second time (no trailing newline), while a row masked
    // only by `mask_stdout_keys`/`mask_engine_version` keeps the newline the
    // engine printed.
    if mask.is_empty() {
        masked.push('\n');
    }
    masked
}

/// Point the connectivity probe at a loopback listener.
///
/// `check_network()` is the one environment check whose answer depends on the
/// machine (and whose detail carries a measured latency). A listener makes the
/// answer deterministically "online" on every runner; the detail is masked.
fn network_probe_env(env: &mut Vec<(String, String)>) -> std::net::TcpListener {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    let port = listener.local_addr().expect("listener address").port();
    // The listener must ACCEPT for the whole run, not merely be bound: the
    // shipped engine prints an offline banner to STDOUT (even under `--json`)
    // when the probe fails, so an offline runner makes the payload unparseable.
    // A background thread accepts and closes, so a connect always succeeds.
    let accepting = listener.try_clone().expect("clone listener");
    std::thread::spawn(move || {
        for stream in accepting.incoming() {
            if stream.is_err() {
                return;
            }
        }
    });
    env.push((
        "XPST_NETWORK_PROBE_HOST".to_string(),
        "127.0.0.1".to_string(),
    ));
    env.push(("XPST_NETWORK_PROBE_PORT".to_string(), port.to_string()));
    listener
}

/// The dead loopback base a `dead_endpoints` row pins every provider host to.
///
/// Port 1 is `tcpmux`, which nothing on a build runner listens on, so a connect
/// is refused immediately and identically everywhere — no packet leaves the
/// machine and no DNS lookup happens. The capture script pins the same value
/// (`DEAD_ENDPOINT` in `xtask/scripts/capture_local_surface.py`), and a row's
/// seeded token document names it as its `token_uri` through the `DEAD_ENDPOINT`
/// token, so the environment and the fixture cannot disagree.
const DEAD_ENDPOINT: &str = "http://127.0.0.1:1";

/// Point every provider host at [`DEAD_ENDPOINT`].
///
/// `auth status` is the first command in the engine that opens a socket, and
/// six of its rows reach one on BOTH sides: the Graph row calls
/// `graph.facebook.com` from each engine, the three YouTube rows make Python's
/// `_get_service_direct` refresh against the token's `token_uri`, the X
/// OAuth 1.0a row signs `GET /2/users/me` against `api.twitter.com`, and the
/// self-hosted-PDS row probes the configured Bluesky service. A row that
/// answered `HTTP 400` from the real Meta API on a networked runner and a
/// connect error on an offline one is a fixture that only passed because the
/// runner had a network.
fn dead_endpoint_env(env: &mut Vec<(String, String)>) {
    for name in [
        "XPST_GRAPH_API_BASE",
        "XPST_YOUTUBE_API_BASE",
        "XPST_BLUESKY_SERVICE",
        "XPST_X_API_BASE",
    ] {
        env.push((name.to_string(), DEAD_ENDPOINT.to_string()));
    }
}

/// Take the engine's pidfile lock in a child that outlives the command.
///
/// The guard is an OS advisory lock, so the only honest way to prove it is to
/// have a live holder. The capture script does the same thing in Python
/// (`hold_pidfile`); this is the replay's half, and it must take the lock the
/// same way — `flock(LOCK_EX)` on `<config>/xpst.pid` — or the row would be
/// comparing two different questions.
///
/// The file records a dead pid on purpose: that is the shape the shipped
/// `PidfileLock` warns about and still rejects, which is the behaviour pinned.
struct PidfileHolder {
    child: std::process::Child,
}

impl PidfileHolder {
    fn acquire(config_dir: &std::path::Path) -> Self {
        use std::io::Read;
        std::fs::create_dir_all(config_dir).expect("config dir");
        let path = config_dir.join("xpst.pid");
        let script = format!(
            "import fcntl, os, sys, time\n\
             fd = os.open({path:?}, os.O_CREAT | os.O_RDWR)\n\
             fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)\n\
             os.ftruncate(fd, 0)\n\
             os.lseek(fd, 0, os.SEEK_SET)\n\
             os.write(fd, b'{{\"pid\": 1, \"started_at\": \"2026-01-01T00:00:00\"}}')\n\
             os.fsync(fd)\n\
             sys.stdout.write('held\\n')\n\
             sys.stdout.flush()\n\
             time.sleep(120)\n",
            path = path.display().to_string()
        );
        let mut child = std::process::Command::new("python3")
            .arg("-c")
            .arg(script)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn the pidfile holder");
        let mut line = [0u8; 5];
        child
            .stdout
            .as_mut()
            .expect("holder stdout")
            .read_exact(&mut line)
            .expect("the holder reports it took the lock");
        assert_eq!(&line, b"held\n");
        Self { child }
    }
}

impl Drop for PidfileHolder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn argv_for(row: &Value, profile: &Profile) -> Vec<String> {
    let mut argv: Vec<String> = row["argv"]
        .as_array()
        .expect("argv is an array")
        .iter()
        .map(|argument| {
            argument.as_str().unwrap_or_default().replace(
                "MISSING",
                &profile
                    .path()
                    .join("does-not-exist.yaml")
                    .display()
                    .to_string(),
            )
        })
        .collect();
    if let Some(substitutions) = row.get("substitutions").and_then(Value::as_object) {
        for (token, relative) in substitutions {
            let replacement = profile
                .path()
                .join(relative.as_str().unwrap_or_default())
                .display()
                .to_string();
            argv = argv
                .into_iter()
                .map(|argument| argument.replace(token, &replacement))
                .collect();
        }
    }
    // `PROFILE` is the scratch profile itself: a scenario that writes a file
    // names it inside the profile so the run stays hermetic.
    let root = profile.path().display().to_string();
    argv.into_iter()
        .map(|argument| argument.replace("PROFILE", &root))
        .collect()
}

/// Compare the payload, allowing for the two values the fixture cannot pin:
/// a snapshot's absolute path and its machine-local mtime.
fn assert_payload_matches(expected: &Value, actual: &Value, scenario: &str) {
    let (mut expected, mut actual) = (expected.clone(), actual.clone());
    if let Some(snapshots) = expected
        .get_mut("paused_snapshots")
        .and_then(Value::as_array_mut)
    {
        for snapshot in snapshots.iter_mut() {
            if let Some(name) = snapshot.get("file").and_then(Value::as_str) {
                snapshot["file"] = Value::String(name.to_string());
            }
        }
    }
    if let Some(snapshots) = actual
        .get_mut("paused_snapshots")
        .and_then(Value::as_array_mut)
    {
        for snapshot in snapshots.iter_mut() {
            let Some(path) = snapshot.get("file").and_then(Value::as_str) else {
                continue;
            };
            let name = Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            snapshot["file"] = Value::String(name);
            let Some(stamp) = snapshot.get("modified_at").and_then(Value::as_str) else {
                panic!("{scenario}: snapshot modified_at must be a rendered timestamp");
            };
            assert!(
                xpst_state::status::parse_instant(stamp).is_some(),
                "{scenario}: modified_at `{stamp}` is not a parseable local timestamp"
            );
            snapshot.as_object_mut().unwrap().remove("modified_at");
        }
    }
    if let Some(snapshots) = expected
        .get_mut("paused_snapshots")
        .and_then(Value::as_array_mut)
    {
        for snapshot in snapshots.iter_mut() {
            snapshot.as_object_mut().unwrap().remove("modified_at");
        }
    }
    assert_eq!(actual, expected, "scenario `{scenario}` payload drifted");
}

/// Compare the files a scenario wrote, byte for byte (after the same
/// `<PROFILE>` normalisation the payload gets).
/// Replace the tail of any line that starts with a named prefix.
///
/// `plugins docs` stamps `Auto-generated on <wall clock>` and `analytics
/// export` writes `"exported_at": "<wall clock>"`; two runs never agree on
/// either. The prefix is kept, so the key is still compared and only the value
/// after it is blanked.
fn mask_line_prefixes(text: &str, prefixes: &[String]) -> String {
    text.split('\n')
        .map(|line| {
            for prefix in prefixes {
                if line.starts_with(prefix.as_str()) {
                    return format!("{prefix}<MASK>");
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace the *values* of named top-level keys inside a written JSON file.
///
/// `schedule add` writes a `uuid4` id, an operation id and a wall-clock
/// `created_at` into `schedule.json`; two runs never agree on them. Only those
/// values are substituted — every other byte, including the key order and the
/// `json.dump(indent=2)` separators, is still compared, which is the contract
/// the fire path reads back.
fn mask_file_keys(text: &str, keys: &[String]) -> String {
    if keys.is_empty() {
        return text.to_string();
    }
    let Ok(document) = serde_json::from_str::<Value>(text) else {
        return text.to_string();
    };
    // A `state.json` is an OBJECT whose `posted_videos` is a map of records, so
    // the walk descends into every nested object as well as into a top-level
    // array (a `schedule.json`): a `last_check` stamp lives under `health`, a
    // `claimed_at` under a schedule entry.
    fn walk(node: &Value, keys: &[String], found: &mut Vec<String>) {
        match node {
            Value::Object(map) => {
                for (key, value) in map {
                    // A `null` is NOT a wall clock: masking it would turn "the
                    // engine never stamped this" into "it stamped something",
                    // which is exactly the distinction a `last_check` row
                    // exists to pin.
                    if keys.iter().any(|wanted| wanted == key) && !value.is_null() {
                        found.push(
                            serde_json::to_string(value).expect("serialise the masked value"),
                        );
                    }
                    walk(value, keys, found);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, keys, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(&document, keys, &mut found);
    let mut masked = text.to_string();
    for serialized in found {
        masked = masked.replace(&serialized, "\"<TS>\"");
    }
    masked
}

/// The negative half of a batch row's file assertion.
///
/// The shipped `post_manual` / `post_text` end with `self.state.save()`, so a
/// batch attempt ALWAYS leaves a `state.json` — and a legacy `health` section
/// gains `sources` at the END. A row that seeds one must see it CHANGED; a row
/// that seeds none must see it written. Leaving the seed untouched was the
/// defect, and no batch row recorded `state.json` at all, so nothing could see
/// it.
fn assert_files_absent_after(row: &Value, profile: &Profile, scenario: &str) {
    let Some(absent) = row.get("files_absent_after").and_then(Value::as_array) else {
        return;
    };
    for relative in absent.iter().filter_map(Value::as_str) {
        let path = profile.path().join(relative);
        let seed = row
            .get("seed_after")
            .and_then(Value::as_object)
            .and_then(|seed| seed.get(relative))
            .and_then(Value::as_str);
        let Some(seed) = seed else {
            // The row seeded nothing, so the claim is "the shipped engine
            // materialises it": the file must EXIST.
            assert!(
                path.exists(),
                "scenario `{scenario}`: {relative} was not written but the shipped engine \
                 materialises it"
            );
            continue;
        };
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("scenario `{scenario}`: {relative} unreadable: {error}"))
            .replace(&profile.path().display().to_string(), "<PROFILE>");
        let actual = mask_file_keys(&actual, &mask_list(row, "mask_file_keys"));
        let seed = seed.replace("PROFILE", &profile.path().display().to_string());
        let seed = seed.replace(&profile.path().display().to_string(), "<PROFILE>");
        assert_ne!(
            actual, seed,
            "scenario `{scenario}`: {relative} was left untouched but the shipped engine \
             materialises it"
        );
    }
}

fn assert_files_match(row: &Value, profile: &Profile, scenario: &str) {
    // The negative half: a row that pins a file's ABSENCE (a batch command that
    // must not queue a `schedule.json` the shipped engine never writes).
    if let Some(absent) = row.get("files_absent").and_then(Value::as_array) {
        for relative in absent.iter().filter_map(Value::as_str) {
            assert!(
                !profile.path().join(relative).exists(),
                "scenario `{scenario}`: {relative} was written but the row pins its absence"
            );
        }
    }
    // …and the same for a file the row SEEDS: a batch command that leaves the
    // seed untouched is a different document from the shipped engine's, which
    // materialises `state.json` on every attempt.
    assert_files_absent_after(row, profile, scenario);
    let Some(expected) = row.get("files").and_then(Value::as_object) else {
        return;
    };
    assert!(
        !expected.is_empty(),
        "scenario `{scenario}` records an empty files map"
    );
    for (relative, want) in expected {
        let path = profile.path().join(relative);
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("scenario `{scenario}`: {relative} unreadable: {error}"))
            .replace(&profile.path().display().to_string(), "<PROFILE>");
        let actual = mask_line_prefixes(&actual, &mask_list(row, "mask_lines"));
        let actual = mask_file_keys(&actual, &mask_list(row, "mask_file_keys"));
        assert_eq!(
            actual,
            want.as_str().unwrap_or_default(),
            "scenario `{scenario}`: {relative} differs from the Python engine"
        );
    }
}

#[test]
fn the_fixture_records_the_environment_this_test_pins() {
    // The capture and the replay are two programs; if they pin different
    // environments the fixture is a record of a run this test never repeats,
    // and the difference shows up as a payload mismatch with no cause.
    let document = document();
    let recorded = document
        .get("environment")
        .and_then(Value::as_object)
        .expect("the fixture records the pinned environment");
    let expected: serde_json::Map<String, Value> = PINNED_ENV
        .iter()
        .map(|(name, value)| (name.to_string(), Value::String(value.to_string())))
        .collect();
    assert_eq!(
        recorded, &expected,
        "the fixture was captured under a different environment than this test replays"
    );
}

#[test]
fn every_recorded_scenario_matches_the_python_engine() {
    let document = document();
    let mut checked = 0;
    for row in scenarios(&document) {
        let name = row["name"].as_str().expect("scenario name");
        // A `pidfile_held` row needs `flock` and a `script`-allocated pty, so it
        // is a Unix-only row. The capture records it on Linux; a Windows runner
        // skips it rather than failing on a missing primitive. The count is
        // still asserted above, so the row cannot silently disappear.
        if row
            .get("pidfile_held")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !cfg!(unix)
        {
            continue;
        }
        let profile = Profile::new(name);
        profile.seed(&row["seed"]);
        profile.seed_json(&row["seed_json"]);
        profile.seed_binary(&row["binary"]);
        profile.mark_executable(&row["executable"]);
        profile.seed_sqlite(&row["sqlite"]);
        profile.seed_credentials(&row["credential"]);
        profile.seed_credential_json(&row["credential_json"]);
        let argv = argv_for(row, &profile);
        let mut env = env_for(row, &profile);
        let _listener = row
            .get("network_probe")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .then(|| network_probe_env(&mut env));
        if row
            .get("dead_endpoints")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            dead_endpoint_env(&mut env);
        }
        let config_dir = config_dir_for(row, &profile);
        // A `pidfile_held` row needs a live holder BEFORE the command starts:
        // the guard is an OS advisory lock, so a stale file alone would be
        // stolen rather than refused.
        let _holder = row
            .get("pidfile_held")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .then(|| PidfileHolder::acquire(&config_dir));
        let cwd = row
            .get("cwd")
            .and_then(Value::as_str)
            .map(|_| profile.path().to_path_buf());
        let row_clock = row.get("window_clock").and_then(Value::as_str);
        let (code, stdout, stderr) = run(Invocation {
            binary: binary(),
            profile: &profile,
            argv: &argv,
            env: &env,
            config_dir: &config_dir,
            cwd: cwd.as_deref(),
            row_clock,
            tty: row.get("tty").and_then(Value::as_bool).unwrap_or(false),
            timeout_s: row.get("timeout_s").and_then(Value::as_i64),
        });
        let compare = row["compare"].as_str().expect("compare mode");

        match compare {
            "json" => {
                assert_eq!(
                    code,
                    row["exit_code"].as_i64().unwrap_or(-1) as i32,
                    "scenario `{name}` exit code drifted: {stderr}"
                );
                let mut actual: Value =
                    serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
                        panic!(
                            "scenario `{name}` did not print JSON ({error}):\n{stdout}\n{stderr}"
                        )
                    });
                normalize(
                    &mut actual,
                    &profile,
                    &mask_for(row),
                    &mask_list(row, "mask_findings"),
                    &mask_list(row, "mask_checks"),
                    &mask_list(row, "mask_lines"),
                );
                assert_payload_matches(&row["stdout_json"], &actual, name);
                assert_files_match(row, &profile, name);
                assert_files_absent_after(row, &profile, name);
            }
            "stdout" => {
                assert_eq!(
                    code,
                    row["exit_code"].as_i64().unwrap_or(-1) as i32,
                    "scenario `{name}` exit code drifted: {stderr}"
                );
                let expected = row["stdout"]
                    .as_str()
                    .expect("stdout scenarios record the text");
                let actual = stdout.replace(&profile.path().display().to_string(), "<PROFILE>");
                let actual = masked_stdout(&actual, row);
                assert_eq!(actual, expected, "scenario `{name}` stdout drifted");
                // A `stdout` row that records a written file compares it too.
                // It did not, and that is how a whole-file difference in
                // `state.json` (compact `serde_json` separators where the
                // shipped engine writes `json.dump`'s `", "` / `": "`) survived
                // five review rounds: every batch row is a `stdout` row, so
                // `files` was recorded and never asserted.
                assert_files_match(row, &profile, name);
                // …and the negative half: a batch command that leaves a seeded
                // `state.json` untouched (or writes none at all) is a different
                // document from the shipped engine's, which materialises it on
                // every attempt.
                assert_files_absent_after(row, &profile, name);
            }
            "text" => {
                // The config-error path is Rich text on stdout plus a
                // RichHandler block on stderr, even under `--json`; both are
                // the expectation, and the backup the run wrote is part of it.
                //
                // A `timeout_s` row is a LOOP the harness kills, so the exit
                // code is the signal's and is not a property of the engine.
                if row.get("timeout_s").is_none() {
                    assert_eq!(
                        code,
                        row["exit_code"].as_i64().unwrap_or(-1) as i32,
                        "scenario `{name}` exit code drifted: {stderr}"
                    );
                }
                let root = profile.path().display().to_string();
                let expected_stdout = row["stdout"]
                    .as_str()
                    .expect("text scenarios record stdout");
                let mut actual_stdout = normalize_clock(&normalize_separators(
                    &stdout
                        .replace(&root, "<PROFILE>")
                        .replace("python -m xpst", "xpst"),
                ));
                if row
                    .get("strip_log_block")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    // A `tty` row has ONE stream, so the shipped engine's
                    // `setup_logging` block arrives interleaved with the
                    // command's own lines. The Rust CLI has no logging
                    // subsystem, so the block is a named divergence — but the
                    // command's own output is still compared exactly, which
                    // means the block is removed rather than the row masked.
                    actual_stdout = strip_log_block(&actual_stdout);
                }
                if row
                    .get("strip_table")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    // The shipped text mode renders a Rich table; the Rust CLI
                    // prints plain lines. The table is the named divergence, so
                    // it is removed and the banner/verdict lines are still
                    // compared exactly.
                    actual_stdout = strip_table(&actual_stdout);
                }
                assert_eq!(
                    actual_stdout, expected_stdout,
                    "scenario `{name}` stdout drifted"
                );
                let expected_stderr = row["stderr"]
                    .as_str()
                    .expect("text scenarios record stderr");
                // `python -m xpst` → `xpst`: the ledger's standing usage-error
                // divergence (the capture script normalises the same token).
                let actual_stderr = normalize_clock(&normalize_separators(
                    &stderr
                        .replace(&root, "<PROFILE>")
                        .replace("python -m xpst", "xpst"),
                ));
                if expected_stderr == "<DIVERGENT>" {
                    // The row names its own divergence (`stderr_divergence`):
                    // the shipped `setup_logging` RichHandler block, which the
                    // Rust CLI does not run. The stdout bytes are still compared
                    // exactly above; only this stream is exempt, and the reason
                    // is in the fixture.
                    assert!(
                        row.get("stderr_divergence").is_some(),
                        "scenario `{name}` masks stderr without naming why"
                    );
                } else {
                    assert_eq!(
                        actual_stderr, expected_stderr,
                        "scenario `{name}` stderr drifted"
                    );
                }
                assert_backups_match(row, &profile, name);
            }
            "digest" => {
                // `providers` prints ~54 kB; the fixture pins a digest of the
                // exact stdout instead of the document. Any byte change fails,
                // and `capture_local_surface.py --check-with` prints the real
                // diff in CI.
                assert_eq!(
                    code,
                    row["exit_code"].as_i64().unwrap_or(-1) as i32,
                    "scenario `{name}` exit code drifted: {stderr}"
                );
                let actual = stdout.replace(&profile.path().display().to_string(), "<PROFILE>");
                let expected = row["stdout_digest"]
                    .as_str()
                    .expect("digest scenarios record the digest");
                assert_eq!(
                    fnv1a64(&actual),
                    expected,
                    "scenario `{name}` stdout drifted ({} bytes, expected {}):\n{}",
                    actual.len(),
                    row["stdout_bytes"].as_u64().unwrap_or(0),
                    actual.chars().take(400).collect::<String>()
                );
                assert_eq!(
                    actual.len() as u64,
                    row["stdout_bytes"].as_u64().unwrap_or(0),
                    "scenario `{name}` stdout length drifted"
                );
            }
            "exit" => {
                assert_eq!(
                    code,
                    row["exit_code"].as_i64().unwrap_or(-1) as i32,
                    "scenario `{name}` exit code drifted: {stderr}"
                );
            }
            "divergence" => {
                let expected = row["rust_exit_code"]
                    .as_i64()
                    .expect("divergence rows name the rust exit code");
                assert_eq!(
                    code, expected as i32,
                    "scenario `{name}` divergence drifted"
                );
                assert!(
                    !row["why"].as_str().unwrap_or("").trim().is_empty(),
                    "scenario `{name}` is a divergence with no recorded reason"
                );
                assert_ne!(
                    row["exit_code"].as_i64(),
                    row["rust_exit_code"].as_i64(),
                    "scenario `{name}` is recorded as a divergence but both engines now agree — \
                     drop the row or the note is stale"
                );
            }
            other => panic!("scenario `{name}` has unknown compare mode `{other}`"),
        }
        checked += 1;
    }
    assert_eq!(checked, EXPECTED_SCENARIOS);
}

#[test]
fn a_fresh_profile_is_created_with_the_same_config_the_python_engine_writes() {
    // The first-run materialization is part of `status`'s behaviour: Python
    // creates the default config rather than failing, and a QA lane that ran
    // only the Rust engine then looked at the profile must find the same file.
    let profile = Profile::new("fresh-config");
    let (code, _stdout, stderr) = run(Invocation {
        binary: binary(),
        profile: &profile,
        argv: &["status".to_string(), "--json".to_string()],
        env: &[],
        config_dir: profile.path(),
        cwd: None,
        row_clock: None,
        tty: false,
        timeout_s: None,
    });
    assert_eq!(code, 0, "status must not fail on a fresh profile: {stderr}");
    let written = std::fs::read_to_string(profile.path().join("config.yaml"))
        .expect("status created the first-run config");
    assert_eq!(
        written,
        xpst_cli::commands::bootstrap::DEFAULT_CONFIG_YAML,
        "the created config is not the Python engine's default document"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(profile.path().join("config.yaml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "the config holds credentials; keep it owner-only"
        );
    }
}

#[test]
fn schedule_list_never_writes_into_the_profile() {
    // Python's manager creates `.schedule.lock` and the directory. The Rust
    // reader is read-only on purpose; a listing must not mutate a paused
    // install's files.
    let profile = Profile::new("schedule-readonly");
    profile.seed(&serde_json::json!({
        "schedule.json": "[{\"id\":\"a\",\"scheduled_time\":\"2026-01-15T09:30:00+00:00\"}]"
    }));
    let before = std::fs::read_dir(profile.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    let (code, _stdout, stderr) = run(Invocation {
        binary: binary(),
        profile: &profile,
        argv: &[
            "schedule".to_string(),
            "list".to_string(),
            "--json".to_string(),
        ],
        env: &[],
        config_dir: profile.path(),
        cwd: None,
        row_clock: None,
        tty: false,
        timeout_s: None,
    });
    assert_eq!(code, 0, "{stderr}");
    let after = std::fs::read_dir(profile.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    assert_eq!(before, after, "schedule list wrote into the profile");
}
