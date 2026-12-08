//! The bidirectional cycle: `CrossPostEngine.check_and_post_bidirectional`.
//!
//! Parity target: `src/xpst/engine.py:1624` (`check_and_post_bidirectional`),
//! `src/xpst/engine.py:1712` (`_process_bidirectional_post`) and
//! `src/xpst/monitor.py` (`PostMonitor.check_all_sources`,
//! `_get_dedup_skip_targets`, `_get_missing_targets`, `_is_too_old`).
//!
//! `run --bidirectional` is NOT "fetch every source and publish each item to the
//! run's resolved targets". It is a different cycle with four rules of its own,
//! and each one is load-bearing:
//!
//! 1. **The posting window is a precondition, not a per-destination deferral.**
//!    `check_and_post_bidirectional` returns an EMPTY result list outside
//!    08:00–23:00 local (`if not self.anti_bot.should_post_now(): return
//!    results`), so nothing is fetched and nothing is downloaded. The CLI then
//!    reports `no_new_videos` with exit 0 — the same document a quiet cycle
//!    produces.
//! 2. **The record key is the COMPOSITE id.** `PostMonitor.make_composite_key`
//!    is `"{source_platform}:{video_id}"`, and `_process_bidirectional_post`
//!    builds its `CrossPostResult` with `video_id=post.composite_key`. The
//!    unidirectional cycle keys on the raw source id; the two must not collide.
//! 3. **A post is cross-posted to the OTHER platforms.** `_get_missing_targets`
//!    skips the source platform ("don't cross-post back to where it came from")
//!    and asks `state.is_cross_posted(composite_key, platform)` — the composite
//!    key, not the raw id.
//! 4. **Dedupe and the 24-hour window.** A caption whose hash already sits on
//!    another platform is skipped for that platform
//!    (`_get_dedup_skip_targets`), and an item older than
//!    `MAX_CROSS_POST_AGE_HOURS` (24) is not a candidate at all.
//!
//! The publish itself goes through the same composition root as every other
//! batch command ([`crate::candidates::publish_request`]); this module only
//! decides WHICH items and WHICH destinations.

use std::path::Path;

use serde_json::Value;

use xpst_source::service::{SourceService, VideoMetadata};
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

use crate::candidates::{publish_request, BatchContext, CandidateRun};
use crate::live::compute_caption_hash;
use crate::request::PostRequest;

/// `MAX_CROSS_POST_AGE_HOURS` (`src/xpst/monitor.py:37`).
pub const MAX_CROSS_POST_AGE_HOURS: i64 = 24;

/// One item the bidirectional cycle decided to cross-post (`NewPost`).
#[derive(Debug, Clone, PartialEq)]
pub struct NewPost {
    /// The source's own id.
    pub video_id: String,
    /// `"{source_platform}:{video_id}"` — the record key.
    pub composite_key: String,
    /// The source platform.
    pub source_platform: String,
    /// The caption the post carries.
    pub caption: String,
    /// The destinations that still need it (the source platform excluded).
    pub target_platforms: Vec<String>,
    /// `compute_caption_hash(caption)` — the dedupe key.
    pub content_hash: String,
}

/// `PostMonitor.make_composite_key(source_platform, video_id)`.
#[must_use]
pub fn composite_key(source_platform: &str, video_id: &str) -> String {
    format!("{source_platform}:{video_id}")
}

/// `PostMonitor._is_too_old(created_at)`.
///
/// A `datetime` older than 24 hours is too old; a string is parsed first and an
/// unparseable one is NOT too old (the shipped `except (ValueError, TypeError):
/// return False`). The source's `upload_date` is `YYYYMMDD`, which
/// `datetime.fromisoformat` reads as a date at midnight.
#[must_use]
pub fn is_too_old(timestamp: &str, now: jiff::Timestamp) -> bool {
    let text = timestamp.trim();
    if text.is_empty() {
        return false;
    }
    let Some(instant) = parse_source_timestamp(text) else {
        return false;
    };
    let age = now.as_second() - instant.as_second();
    age > MAX_CROSS_POST_AGE_HOURS * 3600
}

/// A source's own creation stamp as an instant.
///
/// `YYYYMMDD` (yt-dlp's `upload_date`) is a date at midnight; an ISO-8601 value
/// keeps its instant; a naive value is local wall clock, which is what
/// `datetime.fromisoformat` + `datetime.now()` compares against.
fn parse_source_timestamp(text: &str) -> Option<jiff::Timestamp> {
    if text.len() == 8 && text.bytes().all(|byte| byte.is_ascii_digit()) {
        let date: jiff::civil::Date = format!("{}-{}-{}", &text[0..4], &text[4..6], &text[6..8])
            .parse()
            .ok()?;
        return date
            .at(0, 0, 0, 0)
            .to_zoned_datetime(crate::window::local_zone())
            .ok()
            .map(|zoned| zoned.timestamp());
    }
    let aware = text.ends_with('Z')
        || text.ends_with('z')
        || text
            .split_once('T')
            .is_some_and(|(_, tail)| tail.contains('+') || tail[1..].contains('-'));
    if aware {
        return text.parse::<jiff::Timestamp>().ok();
    }
    let civil: jiff::civil::DateTime = text.parse().ok()?;
    civil
        .to_zoned_datetime(crate::window::local_zone())
        .ok()
        .map(|zoned| zoned.timestamp())
}

/// `PostMonitor.check_all_sources(max_per_source)`.
///
/// `sources` is the map the shipped engine initialised
/// ([`SourceService::initialised_source_names`]); `platforms` is the set of
/// enabled destinations (`engine._platforms`). A source that raises is logged
/// and skipped — the shipped `except Exception: continue` — so one dead source
/// does not stop the others.
pub fn check_all_sources(
    service: &SourceService,
    state: &Value,
    platforms: &[String],
    max_per_source: usize,
    now: jiff::Timestamp,
) -> Vec<NewPost> {
    let mut new_posts = Vec::new();
    for source_name in service.initialised_source_names() {
        let videos = match service.fetch(&source_name, max_per_source) {
            xpst_source::service::FetchOutcome::Fetched(videos) => videos,
            // The shipped `list_videos` raising is caught and the source
            // skipped; an unconfigured source is not in the map at all.
            _ => continue,
        };
        for video in videos {
            if let Some(post) = candidate_post(&video, &source_name, state, platforms, now) {
                new_posts.push(post);
            }
        }
    }
    new_posts
}

/// One fetched item as a `NewPost`, or `None` when it needs nothing.
fn candidate_post(
    video: &VideoMetadata,
    source_name: &str,
    state: &Value,
    platforms: &[String],
    now: jiff::Timestamp,
) -> Option<NewPost> {
    // Time window: skip videos older than 24 hours.
    if is_too_old(&video.timestamp, now) {
        return None;
    }
    let key = composite_key(source_name, &video.video_id);
    let content_hash = compute_caption_hash(&video.caption);
    // Dedupe: a caption already on another platform is skipped there.
    let skip = dedup_skip_targets(state, &content_hash, source_name, platforms);
    let missing: Vec<String> = platforms
        .iter()
        .filter(|platform| platform.as_str() != source_name)
        .filter(|platform| !is_cross_posted(state, &key, platform))
        .filter(|platform| !skip.iter().any(|skipped| skipped == *platform))
        .cloned()
        .collect();
    if missing.is_empty() {
        return None;
    }
    Some(NewPost {
        video_id: video.video_id.clone(),
        composite_key: key,
        source_platform: source_name.to_string(),
        caption: video.caption.clone(),
        target_platforms: missing,
        content_hash,
    })
}

/// `PostMonitor._get_dedup_skip_targets(content_hash, source_platform)`.
fn dedup_skip_targets(
    state: &Value,
    content_hash: &str,
    source_platform: &str,
    platforms: &[String],
) -> Vec<String> {
    let Some(video_id) = state
        .get("content_hashes")
        .and_then(|hashes| hashes.get(content_hash))
        .and_then(Value::as_str)
    else {
        return Vec::new();
    };
    let Some(posted) = state
        .get("posted_videos")
        .and_then(|videos| videos.get(video_id))
        .and_then(|video| video.get("posted_to"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    posted
        .iter()
        .filter(|(platform, entry)| {
            platform.as_str() != source_platform
                && !entry.is_null()
                && !entry.as_object().is_some_and(serde_json::Map::is_empty)
                && entry.get("deleted").and_then(Value::as_bool) != Some(true)
                && platforms.iter().any(|enabled| enabled == *platform)
        })
        .map(|(platform, _)| platform.clone())
        .collect()
}

/// `StateManager.is_cross_posted(composite_key, platform)`.
fn is_cross_posted(state: &Value, composite_key: &str, platform: &str) -> bool {
    let Some(entry) = state
        .get("posted_videos")
        .and_then(|videos| videos.get(composite_key))
        .and_then(|video| video.get("posted_to"))
        .and_then(|posted| posted.get(platform))
    else {
        return false;
    };
    if entry.is_null() || entry.as_object().is_some_and(serde_json::Map::is_empty) {
        return false;
    }
    entry.get("deleted").and_then(Value::as_bool) != Some(true)
}

/// The `PostRequest` one bidirectional post becomes.
///
/// The record key is the COMPOSITE id and the destination set is the post's own
/// missing targets — never the run's resolved set, because the source platform
/// is excluded by construction.
#[must_use]
pub fn request_for(post: &NewPost, media: &str) -> PostRequest {
    PostRequest {
        media_paths: vec![media.to_owned()],
        body: post.caption.clone(),
        content_type: Some("video".to_owned()),
        platforms: Some(post.target_platforms.clone()),
        all_connected: false,
        visibility: None,
        video_mode: None,
        caption_for: std::collections::BTreeMap::new(),
        now: false,
        record_id: Some(post.composite_key.clone()),
        // `mark_cross_posted` derives the source from the composite key's
        // prefix; stating it keeps the record identical either way.
        source_platform: Some(post.source_platform.clone()),
    }
}

/// Download, compose and publish one bidirectional post.
///
/// The download is the source's own step (a yt-dlp listing carries no media
/// path); a download that fails is a per-candidate failure, reported and
/// counted — never a silent skip.
pub fn publish_post(
    context: &BatchContext<'_>,
    service: &SourceService,
    post: &NewPost,
    downloads: &Path,
) -> CandidateRun {
    let media = match service.download(&post.source_platform, &post.video_id, downloads) {
        Ok(path) => path,
        Err(error) => {
            return CandidateRun {
                video_id: post.composite_key.clone(),
                caption: post.caption.clone(),
                media_path: None,
                download_error: Some(error),
                outcome: None,
            }
        }
    };
    let request = request_for(post, &media);
    let outcome = publish_request(context, &request);
    CandidateRun {
        video_id: post.composite_key.clone(),
        caption: post.caption.clone(),
        media_path: Some(media),
        download_error: None,
        outcome: Some(outcome),
    }
}

/// The `{source, error}` document a source failure contributes.
#[must_use]
pub fn source_failure(source: &str, error: &str) -> Value {
    serde_json::json!({ "source": source, "error": error })
}

/// The destinations the bidirectional cycle would publish to, for a dry run.
#[must_use]
pub fn dry_run_posts(posts: &[NewPost]) -> Vec<Value> {
    posts
        .iter()
        .map(|post| {
            serde_json::json!({
                "source": post.source_platform,
                "video_id": post.video_id,
                "caption": post.caption.chars().take(50).collect::<String>(),
                "targets": post.target_platforms,
            })
        })
        .collect()
}

/// The `ConfigView`/`Host` pair a caller needs, kept out of the signature above
/// so the module reads as the shipped algorithm.
pub type Cycle<'a> = (&'a ConfigView, &'a Host<'a>);

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str, caption: &str, timestamp: &str) -> VideoMetadata {
        VideoMetadata {
            video_id: id.to_string(),
            url: format!("https://www.tiktok.com/@someone/video/{id}"),
            caption: caption.to_string(),
            description: caption.to_string(),
            duration: 12.5,
            content_type: "video".to_string(),
            source_platform: "tiktok".to_string(),
            author: "someone".to_string(),
            media_paths: Vec::new(),
            timestamp: timestamp.to_string(),
            extra: Value::Null,
        }
    }

    fn now() -> jiff::Timestamp {
        "2026-12-04T16:00:00Z".parse().expect("a pinned clock")
    }

    #[test]
    fn the_composite_key_namespaces_the_source() {
        assert_eq!(composite_key("tiktok", "111"), "tiktok:111");
    }

    #[test]
    fn an_item_older_than_a_day_is_not_a_candidate() {
        // 2026-12-01 is three days before the pinned clock.
        assert!(is_too_old("20261201", now()));
        // 2026-12-04 is the same day.
        assert!(!is_too_old("20261204", now()));
        // An empty or unparseable stamp is never too old (the shipped
        // `except (ValueError, TypeError): return False`).
        assert!(!is_too_old("", now()));
        assert!(!is_too_old("not-a-date", now()));
    }

    #[test]
    fn the_source_platform_is_never_a_target() {
        let state = serde_json::json!({"posted_videos": {}, "content_hashes": {}});
        let platforms = vec!["tiktok".to_string(), "youtube".to_string()];
        let post = candidate_post(
            &video("111", "first clip", "20261204"),
            "tiktok",
            &state,
            &platforms,
            now(),
        )
        .expect("a candidate");
        assert_eq!(post.composite_key, "tiktok:111");
        assert_eq!(post.target_platforms, vec!["youtube"]);
    }

    #[test]
    fn a_composite_record_that_already_has_the_destination_is_not_a_candidate() {
        // The record key is the COMPOSITE id: a record under `111` (the
        // unidirectional key) must not make the bidirectional cycle think the
        // post is done, and a record under `tiktok:111` must.
        let platforms = vec!["youtube".to_string()];
        let raw = serde_json::json!({
            "posted_videos": {"111": {"posted_to": {"youtube": {"id": "yt-1"}}}},
            "content_hashes": {},
        });
        assert!(candidate_post(
            &video("111", "first clip", "20261204"),
            "tiktok",
            &raw,
            &platforms,
            now()
        )
        .is_some());
        let composite = serde_json::json!({
            "posted_videos": {"tiktok:111": {"posted_to": {"youtube": {"id": "yt-1"}}}},
            "content_hashes": {},
        });
        assert!(candidate_post(
            &video("111", "first clip", "20261204"),
            "tiktok",
            &composite,
            &platforms,
            now()
        )
        .is_none());
    }

    #[test]
    fn a_caption_already_on_another_platform_is_deduped() {
        // The caption hash resolves to a record that is live on youtube, so the
        // youtube target is skipped and nothing is left to do.
        let hash = compute_caption_hash("first clip");
        let state = serde_json::json!({
            "posted_videos": {
                "youtube:999": {"posted_to": {"youtube": {"id": "yt-9"}}},
            },
            "content_hashes": {hash.clone(): "youtube:999"},
        });
        let platforms = vec!["youtube".to_string()];
        assert!(candidate_post(
            &video("111", "first clip", "20261204"),
            "tiktok",
            &state,
            &platforms,
            now()
        )
        .is_none());
    }

    #[test]
    fn the_caption_hash_is_the_shipped_normalization() {
        // `" ".join(caption.lower().split())` — case and whitespace runs
        // collapse, so these two captions hash the same.
        assert_eq!(
            compute_caption_hash("First   Clip\n"),
            compute_caption_hash("first clip")
        );
        assert_ne!(
            compute_caption_hash("first clip"),
            compute_caption_hash("second clip")
        );
    }
}
