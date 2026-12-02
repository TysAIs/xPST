//! `yt-dlp` resolution and version probing (`xpst.utils.platform`).
//!
//! `doctor`'s environment section, `health`'s source block and `readiness` all
//! ask the same two questions — which `yt-dlp` would the engine invoke, and what
//! version is it — so they share one resolver. A second `which()` would name a
//! different binary than the downloader runs, which is worse than no answer.
//!
//! Order (`resolve_ytdlp_path`): `XPST_YTDLP_PATH` when it exists, `PATH`, then
//! every candidate from `get_ytdlp_fallback_paths` — the installer locations,
//! the running interpreter's `bin/` (a pip/venv install of xPST always carries
//! the yt-dlp console script beside its python, which is what makes daemon mode
//! work when launchd's PATH is `/usr/bin:/bin`), and the fetched-copy media dir
//! (`XPST_MEDIA_BIN_DIR`, else `<config dir>/bin`).
//!
//! Two candidates are Python-specific and cannot be reproduced exactly: the
//! macOS framework-user directory (it embeds the interpreter's major.minor) and
//! `sys.executable`'s directory (a Rust binary's own directory is the closest
//! analogue). Both are recorded as divergences in the ledger.

use std::path::{Path, PathBuf};

/// `resolve_ytdlp_path()`: the binary the engine would invoke, if any.
#[must_use]
pub fn resolve_ytdlp_path() -> Option<String> {
    if let Ok(value) = std::env::var("XPST_YTDLP_PATH") {
        if !value.is_empty() && Path::new(&value).exists() {
            return Some(value);
        }
    }
    if let Some(found) = which("yt-dlp") {
        return Some(found);
    }
    yt_dlp_fallback_paths()
        .into_iter()
        .find(|candidate| is_executable_file(candidate))
        .map(|candidate| candidate.display().to_string())
}

/// `get_ytdlp_fallback_paths()`: every location that can hold the CLI.
///
/// The order is the shipped one, and it matters: `~/.local/bin` is where pip
/// `--user` and xPST's own standalone installer put it, the interpreter's
/// `bin/` is what makes a wheel/venv deployment work with no PATH at all, and
/// the media dir is the fetched copy. A candidate that is not executable is
/// skipped, exactly as `_executable_file` skips it.
#[must_use]
pub fn yt_dlp_fallback_paths() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(windows) {
        if let Some(home) = &home {
            candidates.push(
                home.join("AppData")
                    .join("Local")
                    .join("Programs")
                    .join("Python")
                    .join("Scripts")
                    .join("yt-dlp.exe"),
            );
        }
    } else if let Some(home) = &home {
        candidates.push(home.join(".local").join("bin").join("yt-dlp"));
        if cfg!(target_os = "macos") {
            // `~/Library/Python/<major>.<minor>/bin` — the interpreter's own
            // version, which a Rust binary cannot know. Recorded as a
            // divergence; the venv's `bin/` below covers the same install.
            if let Some(version) = python_version() {
                candidates.push(
                    home.join("Library")
                        .join("Python")
                        .join(version)
                        .join("bin")
                        .join("yt-dlp"),
                );
            }
        }
    }
    // The running interpreter's `bin/`: `sys.executable`'s directory. A Rust
    // binary has no interpreter, so the analogue is the interpreter the engine
    // would ask (`XPST_PYTHON`, else `python3`/`python` on PATH) — the same
    // interpreter `python_module_installed` probes. When there is none, the
    // binary's own directory is the closest honest answer.
    if let Some(interpreter) = python_interpreter() {
        if let Some(parent) = interpreter.parent() {
            candidates.push(parent.join(yt_dlp_name()));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join(yt_dlp_name()));
        }
    }
    if let Some(dir) = media_bin_dir() {
        candidates.push(dir.join(yt_dlp_name()));
    }
    candidates
}

/// `get_media_bin_dir()`: `XPST_MEDIA_BIN_DIR`, else `<config dir>/bin`.
///
/// `XPST_CONFIG_DIR` relocates the config dir, so a scratch profile owns its
/// own bin dir — the same rule the Python helper applies. `xpst-media` already
/// owns that resolution for the ffmpeg/ffprobe fetcher, so this is the same
/// function rather than a second copy that could drift.
#[must_use]
pub fn media_bin_dir() -> Option<PathBuf> {
    xpst_media::media_bin_dir()
}

/// `yt-dlp` / `yt-dlp.exe`.
fn yt_dlp_name() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    }
}

/// `_executable_file()`: a regular file the process may execute.
fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The interpreter the engine would ask: `XPST_PYTHON`, else `python3`, else
/// `python` — resolved to an absolute path so its `bin/` is a real directory.
fn python_interpreter() -> Option<PathBuf> {
    if let Some(interpreter) = std::env::var_os("XPST_PYTHON") {
        if !interpreter.is_empty() {
            let path = PathBuf::from(interpreter);
            return Some(absolute(&path));
        }
    }
    for name in ["python3", "python"] {
        if let Some(found) = which(name) {
            return Some(absolute(Path::new(&found)));
        }
    }
    None
}

/// `sys.version_info.major.minor` for the interpreter the engine would ask.
///
/// Only the macOS framework-user candidate needs it, and only when an
/// interpreter exists; a machine with none simply has no such candidate.
fn python_version() -> Option<String> {
    let interpreter = python_interpreter()?;
    let output = std::process::Command::new(interpreter)
        .arg("-c")
        .arg("import sys; sys.stdout.write(f'{sys.version_info.major}.{sys.version_info.minor}')")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!version.is_empty()).then_some(version)
}

/// Resolve a possibly-relative path against the working directory.
fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// `shutil.which()` for one binary name.
#[must_use]
pub fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.display().to_string());
        }
    }
    None
}

/// `TikTokSource.check_health`'s two yt-dlp facts: `(installed, version)`.
///
/// `installed` is `shutil.which(path) is not None or Path(path).exists()`; the
/// version is `yt-dlp --version`'s stdout, and a non-zero exit or a timeout is
/// `None` rather than an error — the source row reports `status: error` on the
/// install flag alone.
#[must_use]
pub fn yt_dlp_facts(path: &str) -> (bool, Option<String>) {
    let installed = which(path).is_some() || Path::new(path).exists();
    if !installed {
        return (false, None);
    }
    let version = std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|version| !version.is_empty());
    (true, version)
}

/// `importlib.util.find_spec` for one module, asked of an interpreter.
///
/// A Rust binary has no `sys.path`, so the only truthful answer to "is
/// `instagrapi` installed" is to ask the interpreter the Python engine would
/// use. `XPST_PYTHON` is the repo's name for that interpreter; `python3` and
/// `python` are the fallbacks. With no interpreter at all the module is
/// reported absent, which is also true of this engine.
#[must_use]
pub fn python_module_installed(module: &str) -> bool {
    let probe = format!(
        "import importlib.util as u, sys\n\
         try:\n    ok = u.find_spec({module:?}) is not None\n\
         except (ImportError, ValueError):\n    ok = False\n\
         sys.stdout.write('1' if ok else '0')\n"
    );
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(interpreter) = std::env::var_os("XPST_PYTHON") {
        if !interpreter.is_empty() {
            candidates.push(PathBuf::from(interpreter));
        }
    }
    candidates.push(PathBuf::from("python3"));
    candidates.push(PathBuf::from("python"));
    for interpreter in candidates {
        let Ok(output) = std::process::Command::new(&interpreter)
            .arg("-c")
            .arg(&probe)
            .stdin(std::process::Stdio::null())
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        return String::from_utf8_lossy(&output.stdout).trim() == "1";
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absolute_missing_path_is_not_installed() {
        let (installed, version) = yt_dlp_facts("/nonexistent/xpst-yt-dlp");
        assert!(!installed);
        assert_eq!(version, None);
    }

    #[test]
    fn a_stub_binary_reports_its_banner() {
        let dir = std::env::temp_dir().join(format!("xpst-ytdlp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("yt-dlp");
        std::fs::write(&path, "#!/bin/sh\necho 2026.01.01\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (installed, version) = yt_dlp_facts(&path.display().to_string());
        assert!(installed);
        assert_eq!(version.as_deref(), Some("2026.01.01"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_module_that_cannot_exist_is_absent() {
        assert!(!python_module_installed("xpst_no_such_module_xyz"));
    }

    #[test]
    fn a_non_executable_candidate_is_skipped() {
        let dir = std::env::temp_dir().join(format!("xpst-ytdlp-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("yt-dlp");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!is_executable_file(&path), "0644 is not executable");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(is_executable_file(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The resolver's own case: no `XPST_YTDLP_PATH`, an EMPTY `PATH`, and the
    /// binary only beside the interpreter the engine would ask.
    ///
    /// This is the case `utils.platform.resolve_ytdlp_path` exists for — a
    /// pip/venv install always ships the console script next to its python, so
    /// daemon mode works when launchd's PATH is `/usr/bin:/bin`. The resolver
    /// used to stop at `PATH` and report `yt-dlp` absent on a machine that had
    /// it; this pins the two candidates that were missing.
    #[test]
    fn the_resolver_reaches_the_interpreters_bin() {
        // The resolver reads the PROCESS environment, so this test mutates it —
        // and any other test in this binary that resolves `yt-dlp` (or asks an
        // interpreter) races it. The lock is therefore the crate-wide one, not
        // a private one: a per-test mutex serialises this test against itself
        // and nothing else, which is how it came to fail roughly once in twenty
        // full runs while passing in isolation.
        let _guard = crate::ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let dir = std::env::temp_dir().join(format!("xpst-ytdlp-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("empty-path")).unwrap();
        std::fs::create_dir_all(dir.join("media-bin")).unwrap();
        let stub = dir.join("yt-dlp");
        std::fs::write(&stub, "#!/bin/sh\necho 2026.03.03\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let saved: Vec<(&str, Option<std::ffi::OsString>)> = [
            "XPST_YTDLP_PATH",
            "PATH",
            "XPST_PYTHON",
            "XPST_MEDIA_BIN_DIR",
            "XPST_CONFIG_DIR",
        ]
        .into_iter()
        .map(|name| (name, std::env::var_os(name)))
        .collect();
        std::env::remove_var("XPST_YTDLP_PATH");
        std::env::set_var("PATH", dir.join("empty-path"));
        std::env::set_var("XPST_MEDIA_BIN_DIR", dir.join("media-bin"));
        std::env::remove_var("XPST_CONFIG_DIR");

        // 1. The interpreter's `bin/` — the candidate the resolver was missing.
        std::env::set_var("XPST_PYTHON", &stub);
        assert_eq!(
            resolve_ytdlp_path().as_deref(),
            Some(stub.display().to_string().as_str()),
            "the interpreter's bin/ must be probed"
        );

        // 2. The fetched-copy media dir, when the interpreter has no yt-dlp.
        std::env::set_var("XPST_PYTHON", dir.join("empty-path/python"));
        let media_stub = dir.join("media-bin/yt-dlp");
        std::fs::write(&media_stub, "#!/bin/sh\necho 2026.04.04\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&media_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            resolve_ytdlp_path().as_deref(),
            Some(media_stub.display().to_string().as_str()),
            "the media bin dir must be probed"
        );

        // 3. Nothing anywhere: the answer is `None`, not a bare name.
        std::fs::remove_file(&media_stub).unwrap();
        assert_eq!(resolve_ytdlp_path(), None);

        for (name, value) in saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The media dir is `XPST_MEDIA_BIN_DIR`, else `<config dir>/bin`, and the
    /// config dir honours `XPST_CONFIG_DIR` — the shipped helper's rule.
    #[test]
    fn the_media_bin_dir_follows_the_config_dir() {
        // `set_var` is unsafe in edition 2024; this crate is edition 2021, so
        // the process environment can be driven directly. The lock keeps a
        // sibling test from observing the half-set state — and it is the
        // crate-wide one, because `the_resolver_reaches_the_interpreters_bin`
        // writes the same variables.
        let _guard = crate::ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let saved_media = std::env::var_os("XPST_MEDIA_BIN_DIR");
        let saved_config = std::env::var_os("XPST_CONFIG_DIR");
        std::env::remove_var("XPST_MEDIA_BIN_DIR");
        std::env::set_var("XPST_CONFIG_DIR", "/tmp/xpst-media-probe");
        assert_eq!(
            media_bin_dir(),
            Some(PathBuf::from("/tmp/xpst-media-probe/bin"))
        );
        std::env::set_var("XPST_MEDIA_BIN_DIR", "/tmp/xpst-media-override");
        assert_eq!(
            media_bin_dir(),
            Some(PathBuf::from("/tmp/xpst-media-override"))
        );
        match saved_media {
            Some(value) => std::env::set_var("XPST_MEDIA_BIN_DIR", value),
            None => std::env::remove_var("XPST_MEDIA_BIN_DIR"),
        }
        match saved_config {
            Some(value) => std::env::set_var("XPST_CONFIG_DIR", value),
            None => std::env::remove_var("XPST_CONFIG_DIR"),
        }
    }
}
