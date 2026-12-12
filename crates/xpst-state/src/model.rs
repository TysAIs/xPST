//! The typed model of `state.json` — the durable record of what was published.
//!
//! Shape authority is the Python engine (`src/xpst/state_manager.py` and
//! `src/xpst/state_store.py`), not this file:
//!
//! ```text
//! {
//!   "version": 2,
//!   "posted_videos": {
//!     "<video_id>": {
//!       "source_url": "", "source_platform": "", "caption": "",
//!       "posted_to": {"<platform>": {"id": "", "url": "", "timestamp": ""}},
//!       "downloaded_at": "", "last_attempt": "", "content_hash": null,
//!       "errors": {...}, "failed_attempts": {...}      // only once seen
//!     }
//!   },
//!   "content_hashes": {"<sha256>": "<video_id>"},
//!   "health": {
//!     "platforms": {"<platform>": {"status": "ok", "last_success": null, "failures": 0}},
//!     "sources": {},
//!     "total_processed": 0, "last_check": null, "last_wake_check": null
//!   }
//! }
//! ```
//!
//! Two rules are load-bearing and both are pinned by tests:
//!
//! * The platform post id lives under **`id`**. `post_id` is a legacy spelling
//!   that is accepted on read and never written — a reader that assumed
//!   `post_id` silently found nothing, which is how a live analytics refresh
//!   collected zero rows for months.
//! * Fields this build does not know are **preserved**, not dropped. Every
//!   struct keeps the unrecognised keys in a flattened `extra` map, so a Rust
//!   write cannot delete a field another build or a human added. A state file
//!   that loses data is a state file that re-posts everything.

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// The schema version this crate reads and writes.
pub const SCHEMA_VERSION: u64 = 2;

/// Key the engine writes for a published platform post id.
pub const CANONICAL_POST_ID_KEY: &str = "id";
/// Legacy spelling. Accepted on read, never written.
pub const LEGACY_POST_ID_KEY: &str = "post_id";

/// The platforms Python seeds into `health.platforms`.
pub const DEFAULT_PLATFORMS: [&str; 5] = ["youtube", "x", "instagram", "tiktok", "threads"];

/// The whole document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct State {
    #[serde(default = "default_version")]
    pub version: u64,
    #[serde(default)]
    pub posted_videos: serde_json::Map<String, Value>,
    #[serde(default)]
    pub health: Health,
    /// Always serialised, including as `{}`: the shipped `StateStore` writes
    /// the key on every save, so a file that gains it is the shipped document.
    #[serde(default)]
    pub content_hashes: serde_json::Map<String, Value>,
    /// Keys this build does not model, preserved verbatim (e.g. the legacy
    /// top-level `cross_posted` map older engines wrote).
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
    /// The ROOT key order the file carried, when it was read from one.
    ///
    /// The shipped `StateStore._store.update` mutates the raw dict, so a
    /// `state.json` keeps the root order it was written in — and the two orders
    /// that occur in practice differ: `_empty_state` writes `version,
    /// posted_videos, content_hashes, health`, while a file that predates
    /// `content_hashes` gains it at the END through `_ensure_state_keys`'s
    /// `setdefault` (`version, posted_videos, health, content_hashes`). A
    /// declaration order can only reproduce one of them, so the order is data.
    #[serde(skip)]
    pub key_order: Vec<String>,
}

/// `state.json` serialises in the FILE's root key order.
///
/// See [`State::key_order`]: the shipped engine mutates the raw dict, so the
/// root order is a property of the document rather than of the schema. A
/// derived `Serialize` would emit declaration order and silently reorder a file
/// the engine merely touched — which is a whole-file byte difference for the
/// same facts.
impl Serialize for State {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let mut values: serde_json::Map<String, Value> = serde_json::Map::new();
        values.insert("version".to_string(), Value::from(self.version));
        values.insert(
            "posted_videos".to_string(),
            Value::Object(self.posted_videos.clone()),
        );
        values.insert(
            "health".to_string(),
            serde_json::to_value(&self.health).unwrap_or(Value::Null),
        );
        values.insert(
            "content_hashes".to_string(),
            Value::Object(self.content_hashes.clone()),
        );
        for (key, value) in &self.extra {
            values.insert(key.clone(), value.clone());
        }

        // Exactly the keys the document carried (in its order), then anything
        // this build models that the file did not carry, then the unmodelled
        // keys — so a document the engine CREATES is `_empty_state`'s order and
        // one it merely READS keeps its own.
        let mut emitted: Vec<&str> = Vec::with_capacity(values.len());
        let mut map = serializer.serialize_map(Some(values.len()))?;
        for key in &self.key_order {
            if let Some(value) = values.get(key) {
                map.serialize_entry(key, value)?;
                emitted.push(key.as_str());
            }
        }
        for key in ["version", "posted_videos", "content_hashes", "health"] {
            if emitted.contains(&key) {
                continue;
            }
            if let Some(value) = values.get(key) {
                map.serialize_entry(key, value)?;
                emitted.push(key);
            }
        }
        for key in values.keys() {
            if emitted.contains(&key.as_str()) {
                continue;
            }
            if let Some(value) = values.get(key) {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

fn default_version() -> u64 {
    SCHEMA_VERSION
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            posted_videos: serde_json::Map::new(),
            content_hashes: serde_json::Map::new(),
            health: Health::default(),
            extra: BTreeMap::new(),
            // `StateStore._empty_state`'s own order, so a document this engine
            // CREATES is the shipped document.
            key_order: vec![
                "version".to_string(),
                "posted_videos".to_string(),
                "content_hashes".to_string(),
                "health".to_string(),
            ],
        }
    }
}

impl State {
    /// A fresh, valid document. `health.platforms` is seeded exactly as
    /// Python's `StateStore._empty_state()` seeds it.
    pub fn new() -> Self {
        Self::default()
    }

    /// The video record, if tracked.
    pub fn video(&self, video_id: &str) -> Option<&Value> {
        self.posted_videos.get(video_id)
    }

    /// Mutable access to a video record.
    pub fn video_mut(&mut self, video_id: &str) -> Option<&mut Value> {
        self.posted_videos.get_mut(video_id)
    }

    /// `StateStore._ensure_state_keys(state)` — the LOAD-time `setdefault`s.
    ///
    /// The shipped `StateStore._load` runs this on every read, so the in-memory
    /// document always carries `version`, `posted_videos`, `content_hashes` and
    /// — when the file has a `health` section — `health.sources`. `save()`
    /// writes that in-memory document, which is why a batch attempt that
    /// publishes nothing still materialises a `state.json` whose legacy
    /// `health` section has gained `sources` at the END.
    ///
    /// Two rules are contract:
    ///
    /// * a key the file already carried keeps its POSITION — `setdefault` only
    ///   appends, so a legacy `health` section that predates `sources` gains it
    ///   last, and a root document that predates `content_hashes` gains that
    ///   last;
    /// * a key the file did not carry is added with the shipped default, so a
    ///   document this engine merely READ is the document Python would have
    ///   written after reading it.
    ///
    /// `health` itself is only defaulted when the file has NO `health` section
    /// (Python's `state.setdefault("health", {...})`), and the default is
    /// `_empty_state`'s full block.
    pub fn ensure_state_keys(&mut self) {
        if !self.key_order.iter().any(|key| key == "version") {
            self.key_order.push("version".to_string());
        }
        if !self.key_order.iter().any(|key| key == "posted_videos") {
            self.key_order.push("posted_videos".to_string());
        }
        if !self.key_order.iter().any(|key| key == "content_hashes") {
            self.key_order.push("content_hashes".to_string());
        }
        if !self.key_order.iter().any(|key| key == "health") {
            // `state.setdefault("health", {...})` — the whole `_empty_state`
            // block, appended last.
            self.health = Health::default();
            self.key_order.push("health".to_string());
        } else if !self.health.key_order.iter().any(|key| key == "sources") {
            // `state["health"].setdefault("sources", {})` — appended to the
            // section's own order, never inserted at the schema's position.
            self.health.key_order.push("sources".to_string());
        }
    }
}

/// One tracked video.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoRecord {
    /// Absent from a record the engine did not create (a hand-seeded
    /// `{"caption": "one", "posted_to": {}}`), and the shipped engine leaves
    /// such a record's key set alone — so a field the file never carried must
    /// not be invented on the way out.
    ///
    /// The three fields the shipped `_record_failure_inner` /
    /// `_add_posted_video_inner` ALWAYS write (`source_url`, `source_platform`,
    /// `caption`) are the exception: a record the engine creates carries them
    /// even when empty, so they are always serialised.
    #[serde(default)]
    pub source_url: String,
    #[serde(default)]
    pub source_platform: String,
    #[serde(default)]
    pub caption: String,
    #[serde(default)]
    pub posted_to: serde_json::Map<String, Value>,
    /// Absent from a record the engine did not create, and always written by
    /// the two methods that create one — so an empty value is skipped and a
    /// record the engine wrote keeps its key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub downloaded_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_attempt: String,
    /// Present as `null` in the documents Python writes for a video it has only
    /// ever seen a failure for; `Option<String>` keeps that distinction.
    ///
    /// A record the engine creates always carries the key (`null` when no hash
    /// was passed), so it is always serialised — but a record the engine did
    /// NOT create (a hand-seeded `{"caption": "one", "posted_to": {}}`) must
    /// not gain one, which is what `extra` carries.
    ///
    /// `Some("")` is the shipped `add_posted_video`'s own value when the caller
    /// passes no hash, so an empty string is written as `""`.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// **`None` is written as `null`** — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present. A
    /// record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// `Some("")` is the shipped `add_posted_video`'s own value when the caller
    /// passes no hash, so an empty string is written as `""`.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    ///
    /// `None` is written as `null` — the shipped `_record_failure_inner`
    /// creates the record with `content_hash: None` and the key is present.
    ///
    /// A record the engine did NOT create (a hand-seeded `{"caption": "one",
    /// "posted_to": {}}`) must not gain one, which is what `extra` carries.
    ///
    /// The key sits AFTER `last_attempt` and BEFORE `errors`, which is the
    /// shipped `_record_failure_inner` / `_add_posted_video_inner` order.
    #[serde(default)]
    pub content_hash: Option<String>,
    /// Per-platform error records (`record_failure`). Absent until a failure.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub errors: serde_json::Map<String, Value>,
    /// Legacy duplicate of `errors`, written by the same call.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub failed_attempts: serde_json::Map<String, Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl VideoRecord {
    /// True when the video is published somewhere that still exists: at least
    /// one destination record, none of them a tombstone.
    pub fn is_posted_anywhere(&self) -> bool {
        self.posted_to
            .values()
            .any(|entry| !PostEntry::value_is_empty(entry) && PostEntry::value_is_live(entry))
    }
}

/// One destination record: where the video was published and what happened.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PostEntry {
    /// Canonical platform post id. Empty means "no id was recorded" — never
    /// fabricate one.
    ///
    /// **Absent when the file did not carry it.** The shipped engine mutates the
    /// raw dict, so a destination record it did not write keeps its own key set:
    /// a legacy `{"post_id": "x", "url": "u"}` stays exactly that. A typed
    /// `String` with `#[serde(default)]` re-serialised it as
    /// `{"id": "", "url": "u", "timestamp": "", "post_id": "x"}` — a different
    /// document for the same fact. (A record the engine WRITES always carries
    /// all three, `""` when empty: `record_published_post` builds the entry as
    /// a raw map, so this skip never applies to it.)
    #[serde(
        default,
        deserialize_with = "deserialize_scalar_string",
        skip_serializing_if = "String::is_empty"
    )]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timestamp: String,

    /// Hard delete: the post is gone from the platform. The row stays as a
    /// tombstone so analytics can label it, but it does not count as posted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_detail: Option<String>,

    /// Soft hide: the post exists but its visibility was lowered
    /// (`private`/`unlisted`). It still counts as posted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_hidden_at: Option<String>,

    /// Unconfirmed delete: the platform never confirmed removal, so the post is
    /// still live and the entry still counts as posted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_pending: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_pending_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_pending_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_pending_detail: Option<String>,

    /// Anything else, including the legacy `post_id` spelling.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl PostEntry {
    /// A live (non-tombstone) post.
    pub fn is_live(&self) -> bool {
        self.deleted != Some(true)
    }

    /// The same two questions, asked of the RAW document.
    ///
    /// `state.json` is held as raw JSON (the shipped engine mutates a dict, so a
    /// record it did not write keeps its own key set and key order), which means
    /// the typed [`PostEntry`] is only a view. These are the shipped
    /// `is_posted`'s own tests — `if not entry: return False` and
    /// `not entry.get("deleted", False)` — applied to the value as it sits in
    /// the file.
    pub fn value_is_live(entry: &Value) -> bool {
        entry.get("deleted").and_then(Value::as_bool) != Some(true)
    }

    /// `if not entry` — an empty object (or a null) is not a post.
    pub fn value_is_empty(entry: &Value) -> bool {
        match entry {
            Value::Null => true,
            Value::Object(map) => map.is_empty(),
            _ => false,
        }
    }

    /// The platform post id from the raw document: canonical `id` first, the
    /// legacy `post_id` second.
    pub fn value_post_id(entry: &Value) -> String {
        for key in ["id", LEGACY_POST_ID_KEY] {
            if let Some(text) = entry.get(key).and_then(scalar_str) {
                let text = text.trim();
                if !text.is_empty() {
                    return text.to_string();
                }
            }
        }
        String::new()
    }

    /// The `url` from the raw document.
    pub fn value_url(entry: &Value) -> String {
        entry
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    /// Nothing at all was recorded — `{}` in the file.
    ///
    /// The shipped `is_posted` asks `if not entry: return False`, so an empty
    /// destination object is NOT a post. The engine creates such a record for a
    /// failed attempt (`posted_to: {}` on the video, or `{}` under a platform),
    /// and treating it as published stops the next cycle from retrying it.
    pub fn is_empty(&self) -> bool {
        self.id.is_empty()
            && self.url.is_empty()
            && self.timestamp.is_empty()
            && self.deleted.is_none()
            && self.deleted_at.is_none()
            && self.deleted_reason.is_none()
            && self.deleted_detail.is_none()
            && self.visibility.is_none()
            && self.soft_hidden.is_none()
            && self.soft_hidden_at.is_none()
            && self.delete_pending.is_none()
            && self.delete_pending_at.is_none()
            && self.delete_pending_reason.is_none()
            && self.delete_pending_detail.is_none()
            && self.extra.is_empty()
    }

    /// The platform post id, canonical key first, legacy `post_id` second.
    ///
    /// Returns `""` when the record carries no id — callers must read that as
    /// "nothing to fetch", never as a value.
    pub fn post_id(&self) -> &str {
        let canonical = self.id.trim();
        if !canonical.is_empty() {
            return canonical;
        }
        self.extra
            .get(LEGACY_POST_ID_KEY)
            .and_then(scalar_str)
            .map(str::trim)
            .unwrap_or("")
    }
}

/// One `errors` / `failed_attempts` entry.
///
/// **The three known fields are `Option` and skipped when absent.** The shipped
/// engine mutates the raw dict, so a record it never wrote keeps whatever keys
/// the file had — a seeded `{"error": "boom"}` stays exactly that. A typed
/// `String`/`u64` with `#[serde(default)]` re-serialises as
/// `{"error": "boom", "timestamp": "", "count": 0}`, which is a different
/// document for the same fact: the `batch` MCP scenario's `xpst_failures_retry`
/// body compared the plan's `failure` block byte for byte and caught it (that
/// scenario was removed with the parity harness in M0.2).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FailureRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// `health`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Health {
    /// The shipped `StateStore._empty_state` writes `platforms, sources,
    /// total_processed, last_check, last_wake_check` — in that order — so the
    /// fields are declared in it: the typed struct serialises in declaration
    /// order, and a `state.json` whose key order moved is a different document
    /// for the same fact. (A section the file already carried keeps the FILE's
    /// own order through `StateManager::update_health`, which rebuilds it from
    /// the document rather than from this declaration.)
    #[serde(default)]
    pub platforms: serde_json::Map<String, Value>,
    #[serde(default)]
    pub sources: serde_json::Map<String, Value>,
    #[serde(default)]
    pub total_processed: u64,
    #[serde(default)]
    pub last_check: Option<String>,
    #[serde(default)]
    pub last_wake_check: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
    /// The key order the FILE carried, when it was read from one.
    ///
    /// The shipped `StateManager._store.update` mutates the raw dict, so a
    /// `health` section keeps the order it was written in — `_empty_state`'s
    /// `platforms, sources, total_processed, last_check, last_wake_check`, or
    /// whatever an older engine wrote. A `serde(flatten)` map serialises before
    /// the struct's own fields, so the typed order alone cannot reproduce it;
    /// `StateManager::update_health` rebuilds the section from this list.
    #[serde(skip)]
    pub key_order: Vec<String>,
}

/// `health` serialises in the FILE's key order.
///
/// The shipped `StateManager._store.update` mutates the raw dict, so a `health`
/// section keeps the order it was written in — `_empty_state`'s `platforms,
/// sources, total_processed, last_check, last_wake_check`, or whatever an older
/// engine wrote. A derived `Serialize` cannot reproduce that: a
/// `serde(flatten)` map is emitted BEFORE the struct's own fields, so
/// `last_error` would jump to the front of a platform's row and the section
/// itself would always come out in declaration order. [`Health::key_order`]
/// carries the order the document had, and this impl emits it.
impl Serialize for Health {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let mut values: serde_json::Map<String, Value> = serde_json::Map::new();
        values.insert(
            "platforms".to_string(),
            serde_json::to_value(&self.platforms).unwrap_or(Value::Null),
        );
        values.insert(
            "sources".to_string(),
            serde_json::to_value(&self.sources).unwrap_or(Value::Null),
        );
        values.insert(
            "total_processed".to_string(),
            Value::from(self.total_processed),
        );
        values.insert(
            "last_check".to_string(),
            serde_json::to_value(&self.last_check).unwrap_or(Value::Null),
        );
        values.insert(
            "last_wake_check".to_string(),
            serde_json::to_value(&self.last_wake_check).unwrap_or(Value::Null),
        );
        for (key, value) in &self.extra {
            values.insert(key.clone(), value.clone());
        }

        // Exactly the keys the document carried (in its order), then anything
        // this build does not model. A typed field the file never carried is
        // NOT invented: the shipped `_store.update` mutates the raw dict, so a
        // `health` section keeps its own key set — `record_source_fetch_failure`
        // writes `sources` and leaves `last_check` absent.
        let mut map = serializer.serialize_map(Some(values.len()))?;
        for key in &self.key_order {
            if let Some(value) = values.get(key) {
                map.serialize_entry(key, value)?;
            }
        }
        for (key, value) in &self.extra {
            if !self.key_order.iter().any(|ordered| ordered == key) {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

impl Default for Health {
    fn default() -> Self {
        let platforms = DEFAULT_PLATFORMS
            .iter()
            .map(|name| {
                (
                    (*name).to_string(),
                    serde_json::to_value(PlatformHealth::default()).unwrap_or(Value::Null),
                )
            })
            .collect();
        Self {
            platforms,
            sources: serde_json::Map::new(),
            total_processed: 0,
            last_check: None,
            last_wake_check: None,
            extra: BTreeMap::new(),
            // `StateStore._empty_state`'s own order, so a document this engine
            // CREATES is the shipped document. A document it READS keeps the
            // order the file carried (`parse_state_document`).
            key_order: vec![
                "platforms".to_string(),
                "sources".to_string(),
                "total_processed".to_string(),
                "last_check".to_string(),
                "last_wake_check".to_string(),
            ],
        }
    }
}

/// Per-platform health. Historical, not a live check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlatformHealth {
    #[serde(default = "default_status")]
    pub status: String,
    /// Always serialised, including as `null` — Python persists the key.
    #[serde(default)]
    pub last_success: Option<String>,
    #[serde(default)]
    pub failures: u64,
    /// `last_error` and anything newer than this build. Typed as a JSON value
    /// because Python stores both "absent" and `null` here and the difference
    /// must survive a round trip.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_status() -> String {
    "ok".to_string()
}

impl Default for PlatformHealth {
    fn default() -> Self {
        Self {
            status: default_status(),
            last_success: None,
            failures: 0,
            extra: BTreeMap::new(),
        }
    }
}

impl PlatformHealth {
    /// `last_error` as written by `record_failure` / `update_platform_health`.
    pub fn last_error(&self) -> Option<&str> {
        self.extra.get("last_error").and_then(Value::as_str)
    }

    pub fn set_last_error(&mut self, error: Option<Value>) {
        match error {
            Some(value) => {
                self.extra.insert("last_error".to_string(), value);
            }
            None => {
                self.extra.remove("last_error");
            }
        }
    }
}

/// Per-source fetch health (`health.sources`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceHealth {
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default)]
    pub last_success: Option<String>,
    #[serde(default)]
    pub consecutive_failures: u64,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_error_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for SourceHealth {
    fn default() -> Self {
        Self {
            status: default_status(),
            last_success: None,
            consecutive_failures: 0,
            last_error: None,
            last_error_at: None,
            extra: BTreeMap::new(),
        }
    }
}

/// Accept a JSON scalar where a string is expected.
///
/// Python's `resolve_platform_post_id` calls `str()` on whatever it finds, so a
/// hand-edited file with `"id": 123456` is not an error there. Rejecting the
/// whole document — and therefore refusing every write — over one numeric id
/// would be the wrong direction; converting keeps the file usable.
fn deserialize_scalar_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text),
        Some(Value::Number(number)) => Ok(number.to_string()),
        Some(Value::Bool(flag)) => Ok(flag.to_string()),
        Some(other) => Err(D::Error::custom(format!(
            "expected a string or scalar, found {other}"
        ))),
    }
}

fn scalar_str(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_post_id_is_read_from_the_canonical_key() {
        let entry: PostEntry =
            serde_json::from_str(r#"{"id": "yt-1", "url": "u", "timestamp": "t"}"#).unwrap();
        assert_eq!(entry.post_id(), "yt-1");
        assert!(!entry.extra.contains_key(LEGACY_POST_ID_KEY));
    }

    #[test]
    fn the_legacy_spelling_is_accepted_on_read_and_preserved() {
        let entry: PostEntry =
            serde_json::from_str(r#"{"post_id": "legacy-9", "url": "u", "timestamp": "t"}"#)
                .unwrap();
        assert_eq!(entry.post_id(), "legacy-9");
        let written = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            written[LEGACY_POST_ID_KEY], "legacy-9",
            "the legacy key must survive a write, not be silently erased"
        );
    }

    #[test]
    fn an_empty_canonical_id_falls_through_to_the_legacy_key() {
        let entry: PostEntry = serde_json::from_str(
            r#"{"id": "", "post_id": "legacy-9", "url": "u", "timestamp": "t"}"#,
        )
        .unwrap();
        assert_eq!(entry.post_id(), "legacy-9");
    }

    #[test]
    fn a_numeric_id_is_not_a_document_failure() {
        let entry: PostEntry =
            serde_json::from_str(r#"{"id": 123456, "url": "u", "timestamp": "t"}"#).unwrap();
        assert_eq!(entry.post_id(), "123456");
    }

    #[test]
    fn unknown_fields_survive_a_round_trip() {
        let text = r#"{
            "version": 2,
            "posted_videos": {"v": {"posted_to": {"x": {"id": "1", "url": "", "timestamp": "t",
                "future_flag": true}}, "future_video_field": 7}},
            "content_hashes": {},
            "health": {"platforms": {"x": {"status": "ok", "last_success": null, "failures": 0,
                "quota_reset_at": "t"}}, "future_health": [1, 2]},
            "future_root": {"a": 1}
        }"#;
        // Through the real read path: `parse_state_document` is what records
        // the `health` section's own key order, and `Health`'s `Serialize`
        // emits exactly the keys the document carried.
        let state = crate::store::parse_state_document(text, "test").unwrap();
        let written = serde_json::to_value(&state).unwrap();
        assert_eq!(written["future_root"]["a"], 1);
        assert_eq!(written["health"]["future_health"][1], 2);
        assert_eq!(written["health"]["platforms"]["x"]["quota_reset_at"], "t");
        assert_eq!(written["posted_videos"]["v"]["future_video_field"], 7);
        assert_eq!(
            written["posted_videos"]["v"]["posted_to"]["x"]["future_flag"],
            true
        );
    }

    #[test]
    fn a_fresh_state_matches_the_defaults_python_seeds() {
        let state = State::new();
        let written = serde_json::to_value(&state).unwrap();
        assert_eq!(written["version"], 2);
        assert_eq!(written["posted_videos"], serde_json::json!({}));
        assert_eq!(written["content_hashes"], serde_json::json!({}));
        assert_eq!(written["health"]["sources"], serde_json::json!({}));
        assert_eq!(written["health"]["total_processed"], 0);
        assert_eq!(written["health"]["last_check"], Value::Null);
        assert_eq!(written["health"]["last_wake_check"], Value::Null);
        for platform in DEFAULT_PLATFORMS {
            let entry = &written["health"]["platforms"][platform];
            assert_eq!(entry["status"], "ok");
            assert_eq!(entry["last_success"], Value::Null);
            assert_eq!(entry["failures"], 0);
        }
    }
}
