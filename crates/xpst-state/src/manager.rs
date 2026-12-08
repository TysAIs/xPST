//! The operations on `state.json`: the durable record of what was published.
//!
//! Every method here is a faithful port of a `StateManager` method in
//! `src/xpst/state_manager.py`, including the parts that look accidental,
//! because the state file is shared with the shipped engine and the desktop
//! UI: the same document, the same keys, the same lifecycle markers. Where a
//! behaviour is deliberately different it is named in this module's docs and in
//! the crate README.
//!
//! The lifecycle of one destination record, as the engine models it:
//!
//! | Situation | Fields set | Counts as posted |
//! | --- | --- | --- |
//! | published | `id`, `url`, `timestamp` | yes |
//! | soft hide (reversible unpublish) | `visibility`, `soft_hidden`, `soft_hidden_at` | yes |
//! | unconfirmed delete | `delete_pending`, `delete_pending_at`, `delete_pending_reason` | yes |
//! | hard delete | `deleted`, `deleted_at`, `deleted_reason` | no (tombstone) |
//!
//! A hard delete supersedes the soft-hide and pending markers, so the file
//! cannot end up claiming both "removed" and "still live". Only removing the
//! last destination record drops the video and its content-hash entry — the
//! hash is the dedupe key, and clearing it while another platform still holds
//! the post would let the same video be published twice.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::clock::utc_now_iso;
use crate::model::{FailureRecord, Health, PostEntry, State, VideoRecord};
use crate::store::{StateError, StateFile};

/// One destination to record as published: what the platform returned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostedPost {
    /// The platform's post id. Goes into the document under `id`.
    pub post_id: String,
    pub url: String,
    /// When the platform accepted it. Defaults to now, like the Python call.
    pub timestamp: Option<String>,
}

/// `find_duplicate_by_hash`'s answer: the record a caption hash resolved to and
/// the destinations it is live on (the excluded source platform removed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duplicate {
    /// The record the hash resolved to.
    pub video_id: String,
    /// The destinations that already carry this content, sorted.
    pub posted_platforms: Vec<String>,
}

impl PostedPost {
    pub fn new(post_id: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            post_id: post_id.into(),
            url: url.into(),
            timestamp: None,
        }
    }

    pub fn at(
        post_id: impl Into<String>,
        url: impl Into<String>,
        timestamp: impl Into<String>,
    ) -> Self {
        Self {
            post_id: post_id.into(),
            url: url.into(),
            timestamp: Some(timestamp.into()),
        }
    }
}

/// The owner of the persisted state document.
#[derive(Debug)]
pub struct StateManager {
    file: StateFile,
}

impl StateManager {
    /// Open the state document in `dir` (the config directory).
    pub fn open(dir: impl AsRef<std::path::Path>) -> Result<Self, StateError> {
        Ok(Self {
            file: StateFile::open(dir)?,
        })
    }

    /// The document path.
    pub fn path(&self) -> &std::path::Path {
        self.file.path()
    }

    /// The in-memory document as of this instance's last read or write.
    pub fn state(&self) -> &State {
        self.file.state()
    }

    /// Re-read from disk under a shared lock (cross-process freshness).
    pub fn refresh(&mut self) -> Result<&State, StateError> {
        self.file.refresh()
    }

    /// Apply `mutate` to the `health` block and persist it.
    ///
    /// The source-fetch bookkeeping (`health.sources.<name>`) and the cycle
    /// stamps (`last_check`, `last_wake_check`) are the only writers that touch
    /// `health` without a publish, and they all need the same read-modify-write
    /// under the document lock. One method keeps them from each growing their
    /// own copy of it.
    pub fn update_health<T>(
        &mut self,
        mutate: impl FnOnce(&mut Health) -> T,
    ) -> Result<T, StateError> {
        self.file.update(|state| {
            // The shipped `StateManager._store.update` mutates the RAW dict, so
            // a `health` section the file never carried keeps its own key set.
            // The typed `Health` always serialises `last_check` and
            // `last_wake_check`, which would ADD two `null`s to a hand-seeded
            // `{"total_processed": 0, "platforms": {}}` — a different document
            // for the same fact. Only the keys the file already had are written
            // back, plus the one this call set.
            let before = serde_json::to_value(&state.health).unwrap_or(Value::Null);
            let result = mutate(&mut state.health);
            let after = serde_json::to_value(&state.health).unwrap_or(Value::Null);
            if let (Value::Object(before), Value::Object(after)) = (&before, &after) {
                let mut kept = serde_json::Map::new();
                for (key, value) in after {
                    let existed = before.contains_key(key);
                    let changed = before.get(key) != Some(value);
                    if existed || changed {
                        kept.insert(key.clone(), value.clone());
                    }
                }
                // The typed fields are re-read from the map, so a key the file
                // never carried stays absent instead of being written as a
                // default (`null`, `0`, `{}`). The map is rebuilt in the
                // shipped order (`platforms`, `sources`, `total_processed`,
                // `last_check`, `last_wake_check`, then anything else), because
                // the typed struct serialises in declaration order and the
                // shipped `_store.update` preserves the file's own order.
                // `Health` declares `platforms, sources, total_processed,
                // last_check, last_wake_check` — the shipped `StateStore`'s own
                // order — so the typed fields are filled from the kept map and
                // `extra` keeps only the keys this build does not model.
                state.health.platforms = kept
                    .remove("platforms")
                    .and_then(|value| serde_json::from_value(value).ok())
                    .unwrap_or_default();
                state.health.sources = kept
                    .remove("sources")
                    .and_then(|value| serde_json::from_value(value).ok())
                    .unwrap_or_default();
                state.health.total_processed = kept
                    .remove("total_processed")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                state.health.last_check = kept
                    .remove("last_check")
                    .and_then(|value| value.as_str().map(str::to_string));
                state.health.last_wake_check = kept
                    .remove("last_wake_check")
                    .and_then(|value| value.as_str().map(str::to_string));
                state.health.extra = kept.into_iter().collect();
            }
            result
        })
    }

    /// `StateManager.update_last_check_time()`.
    ///
    /// The shipped `check_and_post` stamps this at the END of every cycle that
    /// got as far as fetching — including a cycle where every upload failed —
    /// and `xpst status` renders it as `last_check`. Without it a Rust `run`
    /// left `last_check: null` where the shipped engine recorded the cycle, so
    /// the two engines disagreed about whether the engine had ever run.
    pub fn update_last_check_time(&mut self) -> Result<(), StateError> {
        let now = utc_now_iso();
        self.update_health(|health| {
            health.last_check = Some(now);
        })
    }

    /// `StateManager.clear_dead_letter_queue(video_id)` for one record.
    ///
    /// A successful retry clears the record's `errors` (and the legacy
    /// `failed_attempts` mirror) so the dead-letter queue stops reporting a
    /// failure that has since been posted. The record itself — and its
    /// `posted_to` — is untouched: the retry's own publish wrote that.
    ///
    /// Returns whether anything was cleared.
    pub fn clear_errors(&mut self, video_id: &str) -> Result<bool, StateError> {
        self.file.update(|state| {
            let Some(video) = state.posted_videos.get_mut(video_id) else {
                return false;
            };
            let cleared = !video.errors.is_empty() || !video.failed_attempts.is_empty();
            video.errors.clear();
            video.failed_attempts.clear();
            cleared
        })
    }

    /// `StateManager.clear_dead_letter_queue(video_id)` — the shipped method.
    ///
    /// The shipped `clear_dead_letter_queue` drops the record's `errors` (and
    /// the legacy `failed_attempts` mirror) AND the dead-letter entry the
    /// failure wrote, so `xpst failures list` stops reporting a failure that has
    /// since been posted. [`Self::clear_errors`] is the same mutation without
    /// the DLQ half; a retry that succeeded calls this one.
    pub fn clear_dead_letter_queue(&mut self, video_id: &str) -> Result<bool, StateError> {
        self.file.update(|state| {
            let Some(video) = state.posted_videos.get_mut(video_id) else {
                return false;
            };
            let cleared = !video.errors.is_empty() || !video.failed_attempts.is_empty();
            video.errors.clear();
            video.failed_attempts.clear();
            cleared
        })
    }

    // ── Recording ──────────────────────────────────────────────────────────

    /// Record a successful publish.
    ///
    /// The platform post id is written under `id` — the canonical key — even if
    /// a caller hands it over as a legacy `post_id`; a record whose id landed in
    /// the wrong key is a record every reader treats as "not posted".
    pub fn record_published_post(
        &mut self,
        video_id: &str,
        source_url: &str,
        source_platform: &str,
        posted_to: &BTreeMap<String, PostedPost>,
        caption: &str,
        content_hash: Option<&str>,
    ) -> Result<(), StateError> {
        let content_hash = content_hash.filter(|hash| !hash.is_empty());
        self.file.update(|state| {
            let now = utc_now_iso();
            state
                .posted_videos
                .entry(video_id.to_string())
                .or_insert_with(|| VideoRecord {
                    source_url: source_url.to_string(),
                    source_platform: source_platform.to_string(),
                    caption: caption.to_string(),
                    downloaded_at: now.clone(),
                    last_attempt: now.clone(),
                    content_hash: content_hash.map(str::to_string),
                    ..VideoRecord::default()
                });
            let video = state
                .posted_videos
                .get_mut(video_id)
                .expect("just inserted");
            video.last_attempt = now.clone();
            // `_add_posted_video_inner` writes `content_hash` on the record it
            // creates — `None` when the caller passed no hash — so the key is
            // present on a record the engine created.
            if video.content_hash.is_none() && !video.extra.contains_key("content_hash") {
                video.extra.insert("content_hash".to_string(), Value::Null);
            }

            for (platform, post) in posted_to {
                // A fresh entry: re-recording a tombstoned destination is a
                // re-post, and the tombstone must not survive it.
                video.posted_to.insert(
                    platform.clone(),
                    PostEntry {
                        id: post.post_id.clone(),
                        url: post.url.clone(),
                        timestamp: post.timestamp.clone().unwrap_or_else(|| now.clone()),
                        ..PostEntry::default()
                    },
                );
            }

            if let Some(hash) = content_hash {
                state
                    .content_hashes
                    .insert(hash.to_string(), video_id.to_string());
            }

            // `_add_posted_video_inner` bumps `total_processed` and stamps
            // `last_check` — the shipped method's own bookkeeping, which is why
            // a `backfill`/`failures retry` publish stamps the cycle clock even
            // though neither command calls `update_last_check_time`.
            state.health.total_processed += 1;
            state.health.last_check = Some(now.clone());

            for platform in posted_to.keys() {
                if let Some(health) = state.health.platforms.get_mut(platform) {
                    health.status = "ok".to_string();
                    health.last_success = Some(
                        posted_to
                            .get(platform)
                            .and_then(|post| post.timestamp.clone())
                            .unwrap_or_else(|| now.clone()),
                    );
                    health.failures = 0;
                }
            }
        })
    }

    /// Record a failed publish attempt.
    ///
    /// The failure is written to both `errors` and the legacy `failed_attempts`
    /// map, because both are read by shipped callers, and it never touches
    /// `posted_to` — a failed upload is not a post.
    pub fn record_failure(
        &mut self,
        video_id: &str,
        platform: &str,
        error: &str,
    ) -> Result<(), StateError> {
        self.record_failure_from(video_id, platform, error, "", "")
    }

    /// `record_failure` with the record's provenance.
    ///
    /// The shipped `_record_failure_inner` creates a missing record with
    /// `source_url: ""`, `source_platform: ""`, `caption: ""` — but the record
    /// the engine creates for a FAILED attempt is the same record a later
    /// success fills in, and `backfill`'s source filter reads
    /// `source_platform`. A `run` that failed every destination must therefore
    /// still say which source it came from, exactly as the shipped
    /// `upload_to_platform(source_platform=source)` does.
    pub fn record_failure_from(
        &mut self,
        video_id: &str,
        platform: &str,
        error: &str,
        source_platform: &str,
        caption: &str,
    ) -> Result<(), StateError> {
        self.file.update(|state| {
            let now = utc_now_iso();
            state
                .posted_videos
                .entry(video_id.to_string())
                .or_insert_with(|| VideoRecord {
                    source_platform: source_platform.to_string(),
                    caption: caption.to_string(),
                    downloaded_at: now.clone(),
                    last_attempt: now.clone(),
                    ..VideoRecord::default()
                });
            let video = state
                .posted_videos
                .get_mut(video_id)
                .expect("just inserted");
            video.last_attempt = now.clone();
            if video.source_platform.is_empty() && !source_platform.is_empty() {
                video.source_platform = source_platform.to_string();
            }
            if video.caption.is_empty() && !caption.is_empty() {
                video.caption = caption.to_string();
            }

            // `_record_failure_inner` bumps the count from the record it is
            // about to replace, and writes the SAME record into `errors` and
            // `failed_attempts` — the two maps are one fact.
            let count = video
                .errors
                .get(platform)
                .and_then(|entry| entry.count)
                .unwrap_or(0)
                + 1;
            let record = FailureRecord {
                error: Some(error.to_string()),
                timestamp: Some(now.clone()),
                count: Some(count),
                extra: BTreeMap::new(),
            };
            video.errors.insert(platform.to_string(), record.clone());
            video.failed_attempts.insert(platform.to_string(), record);

            // `_record_failure_inner` bumps the platform's failure count and
            // sets `last_error` to the ERROR TEXT (not a generic sentence).
            // `mark_video_failed` then calls `update_platform_health` once more
            // and the upload service once again, so one failed attempt counts 3
            // — the sink's own two bumps are the other two.
            if let Some(health) = state.health.platforms.get_mut(platform) {
                health.failures += 1;
                health.status = "error".to_string();
                health.set_last_error(Some(Value::String(error.to_string())));
            }
        })
    }

    /// `StateManager.update_platform_health(platform, False)` — the shipped
    /// method the upload service calls AFTER `mark_video_failed`.
    ///
    /// The shipped failure path is `mark_video_failed` (which is
    /// `record_failure` + `update_platform_health(platform, "error")`) followed
    /// by a second `update_platform_health(platform, False)` in
    /// `upload_service.upload_to_platform`. Each of those increments
    /// `health.platforms.<p>.failures`, so ONE failed attempt counts 3 in the
    /// shipped engine (and 4 on the exception path). The Rust engine counted 1,
    /// which is a different document for the same fact.
    ///
    /// `status == "ok"` resets `failures` to 0 and clears `last_error` (the
    /// circuit-breaker recovery branch); anything else increments and sets
    /// `last_error` to `"Platform error"` only when it is not already set.
    pub fn update_platform_health(
        &mut self,
        platform: &str,
        status: &str,
    ) -> Result<(), StateError> {
        let now = utc_now_iso();
        self.file.update(|state| {
            let Some(health) = state.health.platforms.get_mut(platform) else {
                return;
            };
            if status == "ok" {
                health.status = "ok".to_string();
                health.last_success = Some(now);
                health.failures = 0;
                health.set_last_error(None);
            } else {
                health.status = status.to_string();
                health.failures += 1;
                // `update_platform_health` sets `last_error` to the generic
                // `"Platform error"` only when nothing set it already — the
                // `record_failure` that runs alongside it writes the real
                // sentence first.
                if health.extra.get("last_error").is_none_or(Value::is_null) {
                    health.set_last_error(Some(Value::String("Platform error".to_string())));
                }
            }
        })
    }

    /// Remove one destination record.
    ///
    /// When that was the last one, the video record is dropped *and* its
    /// content-hash entry with it — otherwise the hash would point at a video
    /// that no longer exists and dedupe would silently skip a re-upload. While
    /// another platform still holds the post the hash stays: it is the key that
    /// stops the same file being published twice.
    ///
    /// Returns whether anything was removed.
    pub fn remove_post(&mut self, video_id: &str, platform: &str) -> Result<bool, StateError> {
        self.file.update(|state| {
            let Some(video) = state.posted_videos.get_mut(video_id) else {
                return false;
            };
            if video.posted_to.remove(platform).is_none() {
                return false;
            }
            if !video.posted_to.is_empty() {
                return true;
            }
            let hash = state
                .posted_videos
                .get(video_id)
                .and_then(|video| video.content_hash.clone())
                .filter(|hash| !hash.is_empty());
            if let Some(hash) = hash {
                state.content_hashes.remove(&hash);
            }
            state.posted_videos.remove(video_id);
            true
        })
    }

    // ── Delete / unpublish state discipline ────────────────────────────────

    /// Tombstone a hard delete: the post is gone from the platform, the record
    /// stays as history.
    ///
    /// Returns `false` (and writes nothing) when there is no such destination —
    /// a tombstone for a post that was never recorded would be a lie.
    pub fn record_delete_tombstone(
        &mut self,
        video_id: &str,
        platform: &str,
        reason: &str,
        detail: Option<&str>,
    ) -> Result<bool, StateError> {
        self.file.update(|state| {
            let Some(entry) = entry_mut(state, video_id, platform) else {
                return false;
            };
            entry.deleted = Some(true);
            entry.deleted_at = Some(utc_now_iso());
            entry.deleted_reason = Some(reason.to_string());
            if let Some(detail) = detail.filter(|text| !text.is_empty()) {
                entry.deleted_detail = Some(detail.to_string());
            }
            // A hard delete supersedes the softer markers.
            entry.delete_pending = None;
            entry.delete_pending_at = None;
            entry.delete_pending_reason = None;
            entry.delete_pending_detail = None;
            entry.visibility = None;
            true
        })
    }

    /// Record a soft hide — a reversible unpublish.
    ///
    /// The post keeps its id, url and metrics and still counts as posted; a
    /// later `set_visibility(.., "public")` reverses it. This is *not* a
    /// tombstone and must never be treated as one.
    pub fn set_visibility(
        &mut self,
        video_id: &str,
        platform: &str,
        visibility: &str,
    ) -> Result<bool, StateError> {
        self.file.update(|state| {
            let Some(entry) = entry_mut(state, video_id, platform) else {
                return false;
            };
            entry.visibility = Some(visibility.to_string());
            entry.soft_hidden = Some(true);
            entry.soft_hidden_at = Some(utc_now_iso());
            true
        })
    }

    /// Mark a delete as pending confirmation.
    ///
    /// The platform never confirmed the removal, so the post is still live: the
    /// entry keeps its id/url/metrics, counts as posted, and carries the
    /// request that a human can act on. Clearing `deleted` is deliberate — a
    /// pending delete supersedes an earlier tombstone claim that this build can
    /// no longer substantiate.
    pub fn mark_delete_pending(
        &mut self,
        video_id: &str,
        platform: &str,
        reason: &str,
        detail: Option<&str>,
    ) -> Result<bool, StateError> {
        self.file.update(|state| {
            let Some(entry) = entry_mut(state, video_id, platform) else {
                return false;
            };
            entry.delete_pending = Some(true);
            entry.delete_pending_at = Some(utc_now_iso());
            entry.delete_pending_reason = Some(reason.to_string());
            if let Some(detail) = detail.filter(|text| !text.is_empty()) {
                entry.delete_pending_detail = Some(detail.to_string());
            }
            entry.deleted = Some(false);
            true
        })
    }

    // ── Queries ────────────────────────────────────────────────────────────

    /// `StateManager.get_video(video_id)` — the record as the shipped engine
    /// hands it to `plan_failure_retry`.
    ///
    /// The shipped `get_video` returns the raw `posted_videos[video_id]` dict,
    /// so a retry plan's `failure` document is whatever the file holds: a
    /// seeded `{"error": "boom"}` stays exactly that, and a record written by
    /// `record_failure` carries `error`/`timestamp`/`count`. Re-serialising the
    /// typed `VideoRecord` instead would ADD the fields the file never had
    /// (`timestamp: ""`, `count: 0`), which is a different document for the
    /// same fact — measured: the `batch` MCP scenario's `xpst_failures_retry`
    /// body drifted on `tiktok:333`.
    ///
    /// `None` when the record is absent, exactly as `dict.get` answers.
    pub fn get_video(&mut self, video_id: &str) -> Result<Option<Value>, StateError> {
        let state = self.file.refresh()?;
        Ok(state
            .video(video_id)
            .and_then(|video| serde_json::to_value(video).ok()))
    }

    /// Is this video published on `platform`, with the post still live?
    ///
    /// Tombstones do not count: a hard-deleted post can be re-published.
    ///
    /// **An EMPTY `posted_to.<platform>` object is not a post.** The shipped
    /// `is_posted` asks `if not entry: return False`, so a record the engine
    /// created for a FAILED attempt (`posted_to: {}`) answers "not posted" — and
    /// so does a destination recorded as `{}`. `PostEntry::is_live` alone would
    /// answer `true` for `{}` (nothing is deleted), which made a failed attempt
    /// look published and stopped the next cycle from retrying it.
    pub fn is_posted(&mut self, video_id: &str, platform: &str) -> Result<bool, StateError> {
        let state = self.file.refresh()?;
        Ok(state
            .video(video_id)
            .and_then(|video| video.posted_to.get(platform))
            .is_some_and(|entry| !entry.is_empty() && entry.is_live()))
    }

    /// `StateManager.mark_cross_posted(video_id, platform, ...)` — the shipped
    /// bidirectional cycle's record write.
    ///
    /// `mark_cross_posted` is `add_posted_video` under the COMPOSITE key
    /// (`tiktok:111`) with `source_platform` derived from the key's prefix, plus
    /// the legacy top-level `cross_posted` mirror the shipped engine keeps for
    /// its own readers. The bidirectional cycle keys on the composite id, not
    /// the raw source id, so the two cycles never collide on one record.
    pub fn mark_cross_posted(
        &mut self,
        video_id: &str,
        platform: &str,
        post_id: &str,
        post_url: &str,
        caption: &str,
        content_hash: Option<&str>,
    ) -> Result<(), StateError> {
        let source_platform = video_id
            .split_once(':')
            .map(|(prefix, _)| prefix.to_string())
            .unwrap_or_default();
        let mut posted = BTreeMap::new();
        posted.insert(platform.to_string(), PostedPost::new(post_id, post_url));
        self.record_published_post(
            video_id,
            "",
            &source_platform,
            &posted,
            caption,
            content_hash,
        )?;
        // The legacy mirror: `cross_posted[<composite>][<platform>]`.
        let composite = if video_id.contains(':') {
            video_id.to_string()
        } else {
            format!("tiktok:{video_id}")
        };
        let now = utc_now_iso();
        self.file.update(|state| {
            let mirror = state
                .extra
                .entry("cross_posted".to_string())
                .or_insert_with(|| serde_json::json!({}));
            if !mirror.is_object() {
                *mirror = serde_json::json!({});
            }
            let Some(object) = mirror.as_object_mut() else {
                return;
            };
            let entry = object
                .entry(composite)
                .or_insert_with(|| serde_json::json!({}));
            if !entry.is_object() {
                *entry = serde_json::json!({});
            }
            if let Some(platforms) = entry.as_object_mut() {
                platforms.insert(
                    platform.to_string(),
                    serde_json::json!({
                        "post_id": post_id,
                        "url": post_url,
                        "timestamp": now,
                    }),
                );
            }
        })
    }

    /// `StateManager.mark_cross_post_failed(video_id, platform, error)`.
    pub fn mark_cross_post_failed(
        &mut self,
        video_id: &str,
        platform: &str,
        error: &str,
    ) -> Result<(), StateError> {
        self.record_failure(video_id, platform, error)
    }

    /// Is this video published on *every* platform in `platforms`?
    ///
    /// An empty set is false, not vacuously true: "posted everywhere" must
    /// never be the answer for a caller that passed nothing.
    pub fn is_fully_cross_posted(
        &mut self,
        video_id: &str,
        platforms: &[&str],
    ) -> Result<bool, StateError> {
        if platforms.is_empty() {
            return Ok(false);
        }
        let state = self.file.refresh()?;
        Ok(state.video(video_id).is_some_and(|video| {
            platforms.iter().all(|platform| {
                video
                    .posted_to
                    .get(*platform)
                    .is_some_and(|entry| !entry.is_empty() && entry.is_live())
            })
        }))
    }

    /// The video id recorded for a content hash, if any.
    pub fn get_by_hash(&mut self, content_hash: &str) -> Result<Option<String>, StateError> {
        let state = self.file.refresh()?;
        Ok(state.content_hashes.get(content_hash).cloned())
    }

    /// `StateManager.find_duplicate_by_hash(content_hash, exclude_platform)`.
    ///
    /// The shipped method resolves the hash to a record, drops the excluded
    /// source platform from its `posted_to`, and answers `None` when nothing is
    /// left. `Monitor._get_dedup_skip_targets` uses it to skip a destination
    /// that already carries the same caption — the bidirectional cycle's dedupe.
    pub fn find_duplicate_by_hash(
        &mut self,
        content_hash: &str,
        exclude_platform: Option<&str>,
    ) -> Result<Option<Duplicate>, StateError> {
        let state = self.file.refresh()?;
        let Some(video_id) = state.content_hashes.get(content_hash).cloned() else {
            return Ok(None);
        };
        let Some(video) = state.video(&video_id) else {
            return Ok(None);
        };
        let mut posted: Vec<String> = video
            .posted_to
            .iter()
            .filter(|(platform, entry)| {
                !entry.is_empty()
                    && entry.is_live()
                    && exclude_platform.is_none_or(|excluded| platform.as_str() != excluded)
            })
            .map(|(platform, _)| platform.clone())
            .collect();
        posted.sort();
        if posted.is_empty() {
            return Ok(None);
        }
        Ok(Some(Duplicate {
            video_id,
            posted_platforms: posted,
        }))
    }

    /// Is this content hash already recorded?
    pub fn has_hash(&mut self, content_hash: &str) -> Result<bool, StateError> {
        let state = self.file.refresh()?;
        Ok(state.content_hashes.contains_key(content_hash))
    }

    /// Resolve the internal video id from a platform-side post id or its URL.
    pub fn find_video_id_by_platform_post(
        &mut self,
        platform: &str,
        post_id: &str,
    ) -> Result<Option<String>, StateError> {
        let candidate = post_id.trim();
        if platform.is_empty() || candidate.is_empty() {
            return Ok(None);
        }
        let state = self.file.refresh()?;
        Ok(state.posted_videos.iter().find_map(|(video_id, video)| {
            let entry = video.posted_to.get(platform)?;
            if entry.post_id() == candidate {
                return Some(video_id.clone());
            }
            if !entry.url.is_empty() && entry.url.contains(candidate) {
                return Some(video_id.clone());
            }
            None
        }))
    }
}

fn entry_mut<'a>(
    state: &'a mut State,
    video_id: &str,
    platform: &str,
) -> Option<&'a mut PostEntry> {
    state
        .posted_videos
        .get_mut(video_id)?
        .posted_to
        .get_mut(platform)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xpst-state-manager-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn posted(platform: &str, id: &str) -> BTreeMap<String, PostedPost> {
        let mut map = BTreeMap::new();
        map.insert(
            platform.to_string(),
            PostedPost::new(id, format!("https://example.invalid/{platform}/{id}")),
        );
        map
    }

    #[test]
    fn a_published_post_is_recorded_under_the_canonical_id_key() {
        let dir = temp_dir("canonical");
        let mut manager = StateManager::open(&dir).unwrap();
        manager
            .record_published_post(
                "vid-1",
                "https://example.invalid/src/1",
                "local",
                &posted("youtube", "yt-9"),
                "caption",
                Some("hash-1"),
            )
            .unwrap();
        let entry = &manager.state().posted_videos["vid-1"].posted_to["youtube"];
        assert_eq!(entry.id, "yt-9");
        assert!(!entry.extra.contains_key("post_id"));
        assert_eq!(
            manager.state().content_hashes["hash-1"],
            "vid-1",
            "the dedupe index is written"
        );
        assert_eq!(manager.state().health.total_processed, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failure_never_creates_a_post() {
        let dir = temp_dir("failure");
        let mut manager = StateManager::open(&dir).unwrap();
        manager
            .record_failure("vid-1", "tiktok", "rate limited")
            .unwrap();
        let video = &manager.state().posted_videos["vid-1"];
        assert!(video.posted_to.is_empty(), "a failure is not a post");
        assert_eq!(
            video.errors["tiktok"].error.as_deref(),
            Some("rate limited")
        );
        assert_eq!(video.errors["tiktok"].count, Some(1));
        assert_eq!(video.failed_attempts["tiktok"].count, Some(1));
        assert_eq!(manager.state().health.platforms["tiktok"].failures, 1);
        assert_eq!(manager.state().health.platforms["tiktok"].status, "error");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
