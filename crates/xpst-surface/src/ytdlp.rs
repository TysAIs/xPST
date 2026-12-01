//! `yt-dlp` resolution and version probing (`xpst.utils.platform`).
//!
//! `doctor`'s environment section, `health`'s source block and `readiness` all
//! ask the same two questions — which `yt-dlp` would the engine invoke, and what
//! version is it — so they share one resolver. A second `which()` would name a
//! different binary than the downloader runs, which is worse than no answer.
//!
//! Order (`resolve_ytdlp_path`): `XPST_YTDLP_PATH` when it exists, `PATH`, then
//! the installer locations. The macOS framework-user directory and
//! `sys.executable`'s directory are Python-specific and recorded as divergences
//! in the ledger.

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
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let candidates = [
        home.join(".local/bin/yt-dlp"),
        home.join("bin/yt-dlp"),
        home.join(".xpst/bin/yt-dlp"),
    ];
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .map(|candidate| candidate.display().to_string())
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
}
