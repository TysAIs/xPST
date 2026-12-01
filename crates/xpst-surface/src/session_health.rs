//! Stored-session presence and age (`cli.py::_session_health`).
//!
//! A stale or challenged session otherwise fails silently at upload time, so
//! every health surface reports the plaintext library-native credential files'
//! presence and age. The files are the ones the runtime actually reads
//! (`PLAINTEXT_CREDENTIAL_FILES`), not the encrypted store.

use std::collections::BTreeMap;
use std::path::Path;

/// `PLAINTEXT_CREDENTIAL_FILES` — the library-native session files whose age
/// `_session_health` reports.
pub const PLAINTEXT_CREDENTIAL_FILES: [(&str, &str); 3] = [
    ("youtube", "youtube_token.json"),
    ("x", "x_cookies.json"),
    ("instagram", "instagram_session.json"),
];

/// One stored session's presence and age.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionHealth {
    pub present: bool,
    pub age_days: Option<i64>,
}

/// `_session_health()`: the plaintext library-native credential files.
///
/// Age can never be negative: clock skew or coarse filesystem timestamps can
/// put `mtime` marginally ahead of now, and a negative age would read as a
/// session from the future.
#[must_use]
pub fn session_health(dir: &Path) -> BTreeMap<String, SessionHealth> {
    let credentials = dir.join("credentials");
    let now = jiff::Timestamp::now().as_second();
    let mut sessions = BTreeMap::new();
    for (name, filename) in PLAINTEXT_CREDENTIAL_FILES {
        let path = credentials.join(filename);
        let present = path.exists();
        let age_days = if present {
            std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .map(|modified| {
                    let modified = jiff::Timestamp::try_from(modified)
                        .map(|stamp| stamp.as_second())
                        .unwrap_or(now);
                    ((now - modified) / 86_400).max(0)
                })
        } else {
            None
        };
        sessions.insert(name.to_string(), SessionHealth { present, age_days });
    }
    sessions
}

/// `_age_days()`: one credential file's age in whole days, `None` when absent.
///
/// `auth_status._age_days` is the per-provider twin of the block above; it
/// takes the configured path rather than the fixed file list.
#[must_use]
pub fn age_days(path: Option<&str>) -> Option<i64> {
    let path = path?;
    if path.is_empty() {
        return None;
    }
    let path = xpst_config::expand_home(path);
    let metadata = std::fs::metadata(&path).ok()?;
    let modified = metadata.modified().ok()?;
    let now = jiff::Timestamp::now().as_second();
    let modified = jiff::Timestamp::try_from(modified)
        .map(|stamp| stamp.as_second())
        .unwrap_or(now);
    Some(((now - modified) / 86_400).max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_profile_reports_every_session_absent() {
        let dir = std::env::temp_dir().join(format!("xpst-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sessions = session_health(&dir);
        assert_eq!(sessions.len(), 3);
        for (name, entry) in &sessions {
            assert!(!entry.present, "{name} must be absent on a fresh profile");
            assert_eq!(entry.age_days, None);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_present_session_reports_zero_days_not_a_negative_age() {
        let dir = std::env::temp_dir().join(format!("xpst-sessions-now-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("credentials")).unwrap();
        std::fs::write(dir.join("credentials/x_cookies.json"), "{}").unwrap();
        let sessions = session_health(&dir);
        assert!(sessions["x"].present);
        assert_eq!(sessions["x"].age_days, Some(0));
        assert!(!sessions["youtube"].present);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_absent_path_has_no_age() {
        assert_eq!(age_days(None), None);
        assert_eq!(age_days(Some("")), None);
        assert_eq!(age_days(Some("/nonexistent/xpst-session.json")), None);
    }
}
