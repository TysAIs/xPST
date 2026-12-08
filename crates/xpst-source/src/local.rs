//! The local-file source (`src/xpst/sources/local.py`).
//!
//! A local path is either one media file or a directory to scan. A directory's
//! files are grouped by stem so `post_001.jpg` + `post_002.jpg` is one carousel
//! (`post`) rather than two posts — the shipped `_group_files` regex
//! (`^(.+?)[-_]?\d+$`) is the contract, and a hand-rolled split gets
//! `post_001` and `post-001` into different groups.
//!
//! `download` copies the file into the download directory under the video id,
//! which is what makes a local run's `state.json` record point at a stable path
//! the next cycle can find.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::extensions::{self, ALL};
use crate::service::VideoMetadata;

/// `LocalSource`.
#[derive(Debug, Clone)]
pub struct LocalSource {
    /// The configured base path, already expanded (`set_path`).
    base_path: Option<PathBuf>,
}

impl LocalSource {
    /// A source with no base path set (`LocalSource(config)`).
    #[must_use]
    pub fn new() -> Self {
        Self { base_path: None }
    }

    /// `set_path`: expand and resolve the base path.
    ///
    /// Python resolves it (`Path(path).expanduser().resolve()`), so a relative
    /// path is absolute by the time it is compared with a file's own path.
    pub fn set_path(&mut self, path: &str) {
        let expanded = xpst_config::expand_home(path);
        let resolved = std::fs::canonicalize(&expanded).unwrap_or_else(|_| PathBuf::from(expanded));
        self.base_path = Some(resolved);
    }

    /// The base path, or the shipped `ValueError` sentence.
    fn base_path(&self) -> Result<&Path, String> {
        self.base_path.as_deref().ok_or_else(|| {
            "No local path configured. Call set_path() or add 'local_path' to config.".to_string()
        })
    }

    /// `list_videos(max_count)`.
    ///
    /// A single file answers one item when its extension is a media extension
    /// (an unsupported file is a warning and an empty list, not an error); a
    /// directory is scanned for every media extension in both cases and grouped.
    pub fn list_videos(&self, max_count: usize) -> Result<Vec<VideoMetadata>, String> {
        let base = self.base_path()?;
        if base.is_file() {
            let suffix = suffix_lower(base);
            if ALL.contains(&suffix.as_str()) {
                return Ok(vec![self.file_metadata(base)]);
            }
            return Ok(Vec::new());
        }
        if !base.is_dir() {
            return Err(format!("Path does not exist: {}", base.display()));
        }

        let mut files: Vec<PathBuf> = Vec::new();
        for extension in ALL {
            for candidate in glob_suffix(base, &format!("*{extension}")) {
                files.push(candidate);
            }
            for candidate in glob_suffix(base, &format!("*{}", extension.to_ascii_uppercase())) {
                files.push(candidate);
            }
        }
        files.sort();
        files.dedup();
        if files.is_empty() {
            return Ok(Vec::new());
        }

        let mut videos = Vec::new();
        for (group_name, group_files) in group_files(&files).into_iter().take(max_count) {
            if group_files.len() == 1 {
                videos.push(self.file_metadata(&group_files[0]));
            } else {
                videos.push(carousel_metadata(&group_files, &group_name));
            }
        }
        Ok(videos)
    }

    /// `_get_video_metadata(file_path)`.
    fn file_metadata(&self, file_path: &Path) -> VideoMetadata {
        let stem = file_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_string();
        let suffix = suffix_lower(file_path);
        let content_type = if extensions::VIDEO.contains(&suffix.as_str()) {
            "video"
        } else if extensions::IMAGE.contains(&suffix.as_str()) {
            "image"
        } else {
            "video"
        };
        let size = std::fs::metadata(file_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        VideoMetadata {
            video_id: stem.clone(),
            url: file_path.display().to_string(),
            caption: stem,
            description: format!(
                "Local file: {}",
                file_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
            ),
            content_type: content_type.to_string(),
            source_platform: "local".to_string(),
            duration: 0.0,
            author: "local".to_string(),
            media_paths: vec![file_path.display().to_string()],
            // `timestamp=None` in the shipped local source.
            timestamp: String::new(),
            extra: serde_json::json!({
                "file_path": file_path.display().to_string(),
                "file_size": size,
                "file_extension": suffix,
            }),
        }
    }

    /// `download(video_id, output_dir)`: copy the file (or the carousel's
    /// files) into the download directory.
    ///
    /// A destination that already exists with a non-zero size is reused, which
    /// is the shipped `format_used: "cached"` branch — the second cycle of a
    /// local run must not re-copy the same bytes.
    pub fn download(&self, video_id: &str, output_dir: &Path) -> Result<Downloaded, String> {
        let base = self.base_path()?;
        let source = find_source_file(video_id, base)
            .ok_or_else(|| format!("File not found: {video_id}"))?;
        std::fs::create_dir_all(output_dir)
            .map_err(|error| format!("cannot create {}: {error}", output_dir.display()))?;

        match source {
            Found::Single(path) => {
                let extension = path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(|extension| format!(".{extension}"))
                    .unwrap_or_default();
                let destination = output_dir.join(format!("{video_id}{extension}"));
                if destination.exists()
                    && std::fs::metadata(&destination)
                        .map(|meta| meta.len())
                        .unwrap_or(0)
                        > 0
                {
                    return Ok(Downloaded {
                        video_path: destination.clone(),
                        media_paths: vec![destination],
                        format_used: "cached".to_string(),
                    });
                }
                std::fs::copy(&path, &destination).map_err(|error| {
                    format!(
                        "cannot copy {} to {}: {error}",
                        path.display(),
                        destination.display()
                    )
                })?;
                Ok(Downloaded {
                    video_path: destination.clone(),
                    media_paths: vec![destination],
                    format_used: "local".to_string(),
                })
            }
            Found::Carousel(paths) => {
                let mut media_paths = Vec::new();
                for (index, path) in paths.iter().enumerate() {
                    let extension = path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .map(|extension| format!(".{extension}"))
                        .unwrap_or_default();
                    let destination = output_dir.join(format!("{video_id}_{index:03}{extension}"));
                    if !destination.exists() {
                        std::fs::copy(path, &destination).map_err(|error| {
                            format!(
                                "cannot copy {} to {}: {error}",
                                path.display(),
                                destination.display()
                            )
                        })?;
                    }
                    media_paths.push(destination);
                }
                Ok(Downloaded {
                    video_path: media_paths.first().cloned().unwrap_or_default(),
                    media_paths,
                    format_used: "local_carousel".to_string(),
                })
            }
        }
    }
}

impl Default for LocalSource {
    fn default() -> Self {
        Self::new()
    }
}

/// What `download` produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Downloaded {
    /// The primary file (the first carousel item for a carousel).
    pub video_path: PathBuf,
    /// Every file the post carries.
    pub media_paths: Vec<PathBuf>,
    /// `"local"`, `"local_carousel"` or `"cached"`.
    pub format_used: String,
}

/// `_find_source_file`'s answer.
enum Found {
    Single(PathBuf),
    Carousel(Vec<PathBuf>),
}

/// `_find_source_file(video_id, base_path)`.
fn find_source_file(video_id: &str, base_path: &Path) -> Option<Found> {
    let direct = Path::new(video_id);
    if direct.exists() {
        if direct.is_file() {
            return Some(Found::Single(direct.to_path_buf()));
        }
        if direct.is_dir() {
            let mut files = Vec::new();
            for extension in ALL {
                files.extend(glob_suffix(direct, &format!("*{extension}")));
            }
            files.sort();
            return (!files.is_empty()).then_some(Found::Carousel(files));
        }
    }

    if base_path.is_dir() {
        let mut matches = Vec::new();
        for extension in ALL {
            matches.extend(glob_suffix(base_path, &format!("{video_id}{extension}")));
            matches.extend(glob_suffix(base_path, &format!("{video_id}.*")));
        }
        matches.sort();
        matches.dedup();
        match matches.len() {
            0 => {}
            1 => return Some(Found::Single(matches.remove(0))),
            _ => return Some(Found::Carousel(matches)),
        }

        let mut grouped = Vec::new();
        for extension in ALL {
            grouped.extend(glob_suffix(base_path, &format!("{video_id}_*{extension}")));
            grouped.extend(glob_suffix(base_path, &format!("{video_id}-*{extension}")));
        }
        if !grouped.is_empty() {
            grouped.sort();
            return Some(Found::Carousel(grouped));
        }
    }
    None
}

/// `_group_files(files)`: `(group_name, files)` sorted by the first file's name.
///
/// The group name is the stem with a trailing `[-_]?\d+` removed, which is the
/// shipped regex. A stem with no numeric suffix is its own group.
fn group_files(files: &[PathBuf]) -> Vec<(String, Vec<PathBuf>)> {
    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for file in files {
        let stem = file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        let group = strip_numeric_suffix(stem);
        groups.entry(group).or_default().push(file.clone());
    }
    let mut ordered: Vec<(String, Vec<PathBuf>)> = groups.into_iter().collect();
    ordered.sort_by(|left, right| {
        let left_name = left.1.first().and_then(|path| path.file_name());
        let right_name = right.1.first().and_then(|path| path.file_name());
        left_name.cmp(&right_name)
    });
    ordered
}

/// `re.match(r"^(.+?)[-_]?\d+$", stem).group(1)`, else the stem.
///
/// Non-greedy `.+?` with an optional separator: `post_001` → `post`,
/// `image12` → `image`, `post-3` → `post`, `v2` → `v`, `post` → `post`.
fn strip_numeric_suffix(stem: &str) -> String {
    let chars: Vec<char> = stem.chars().collect();
    let mut digits_start = chars.len();
    while digits_start > 0 && chars[digits_start - 1].is_ascii_digit() {
        digits_start -= 1;
    }
    if digits_start == chars.len() {
        // No trailing digits: the stem is its own group.
        return stem.to_string();
    }
    // `.+?` must consume at least one character, so an all-digit stem groups
    // under its first digit (`001` -> `0`, which is what Python's regex does).
    let mut prefix_end = digits_start.max(1);
    // The optional separator is consumed only when a prefix character remains.
    if prefix_end > 1 && (chars[prefix_end - 1] == '_' || chars[prefix_end - 1] == '-') {
        prefix_end -= 1;
    }
    chars[..prefix_end].iter().collect()
}

/// `_get_carousel_metadata(files, group_name)`.
fn carousel_metadata(files: &[PathBuf], group_name: &str) -> VideoMetadata {
    let content_type = detect_content_type(files);
    let mut sorted = files.to_vec();
    sorted.sort();
    let parent = sorted
        .first()
        .and_then(|path| path.parent())
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    VideoMetadata {
        video_id: group_name.to_string(),
        url: parent.clone(),
        caption: group_name.to_string(),
        description: format!("Local carousel: {} items", files.len()),
        content_type: content_type.to_string(),
        source_platform: "local".to_string(),
        duration: 0.0,
        author: "local".to_string(),
        media_paths: sorted
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        // `timestamp=None` in the shipped local source.
        timestamp: String::new(),
        extra: serde_json::json!({
            "file_count": files.len(),
            "directory": parent,
        }),
    }
}

/// `_detect_content_type(files)`.
fn detect_content_type(files: &[PathBuf]) -> &'static str {
    if files.len() == 1 {
        let suffix = suffix_lower(&files[0]);
        if extensions::VIDEO.contains(&suffix.as_str()) {
            return "video";
        }
        if extensions::IMAGE.contains(&suffix.as_str()) {
            return "image";
        }
        return "video";
    }
    let has_video = files
        .iter()
        .any(|path| extensions::VIDEO.contains(&suffix_lower(path).as_str()));
    let has_image = files
        .iter()
        .any(|path| extensions::IMAGE.contains(&suffix_lower(path).as_str()));
    match (has_video, has_image) {
        (true, true) => "carousel_mixed",
        (true, false) => "carousel_video",
        _ => "carousel_image",
    }
}

/// `Path.glob(pattern)` for a single-component pattern in `dir`.
///
/// The patterns this crate builds are all one component (`*.mp4`, `post_*.jpg`),
/// so a directory read plus a matcher is the whole of it — and it keeps the
/// crate free of a glob dependency for a feature it does not need.
fn glob_suffix(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut matches: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| glob_match(pattern, name))
        })
        .collect();
    matches.sort();
    matches
}

/// `fnmatch` for the two wildcard shapes the shipped patterns use (`*` only).
fn glob_match(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let mut rest = name;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if index == 0 {
            let Some(stripped) = rest.strip_prefix(part) else {
                return false;
            };
            rest = stripped;
        } else if index == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            let Some(position) = rest.find(part) else {
                return false;
            };
            rest = &rest[position + part.len()..];
        }
    }
    true
}

/// `Path(path).suffix.lower()`.
fn suffix_lower(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_group_name_is_the_shipped_regex() {
        assert_eq!(strip_numeric_suffix("post_001"), "post");
        assert_eq!(strip_numeric_suffix("post-001"), "post");
        assert_eq!(strip_numeric_suffix("image12"), "image");
        assert_eq!(strip_numeric_suffix("v2"), "v");
        assert_eq!(strip_numeric_suffix("post"), "post");
        // An all-digit stem groups under its first digit: `.+?` must consume
        // one character, which is what Python's regex does.
        assert_eq!(strip_numeric_suffix("001"), "0");
        assert_eq!(strip_numeric_suffix("a_1_2"), "a_1");
        // `.+?` must consume one character, so `_001` groups under `_` (the
        // separator is optional and the prefix takes the underscore).
        assert_eq!(strip_numeric_suffix("_001"), "_");
    }

    #[test]
    fn the_glob_matches_the_shipped_patterns() {
        assert!(glob_match("*.mp4", "clip.mp4"));
        assert!(!glob_match("*.mp4", "clip.MP4"));
        assert!(glob_match("post_*.jpg", "post_001.jpg"));
        assert!(!glob_match("post_*.jpg", "other_001.jpg"));
        assert!(glob_match("clip.*", "clip.mp4"));
        assert!(glob_match("clip.mp4", "clip.mp4"));
        assert!(!glob_match("clip.mp4", "clip.mp4.bak"));
    }
}
