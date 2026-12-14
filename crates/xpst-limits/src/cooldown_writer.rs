//! The **writer** half of `rate_cooldowns.json` — the Python engine's cooldown
//! ledger, written by the Rust engine so the two agree during the dual-run
//! window.
//!
//! Design §2.2 / risk #7 / Q3: there are two ledgers and they are not the same
//! file. [`crate::store`] owns `rate_limits.json` (per `platform|account`, epoch
//! milliseconds); `src/xpst/utils/cooldown_store.py` owns
//! `rate_cooldowns.json` (per platform, ISO instants). The Python engine is still
//! the shipped surface, so a Rust publish that recorded a strike only in its own
//! ledger would leave Python believing the account is clear — and the failure
//! mode of that is "posts twice into a live throttle".
//!
//! So a Rust publish writes **both**: the Python schema as the authoritative one
//! (this module), the Rust ledger as the additional per-account record
//! ([`crate::store::LimitsStore::record_hit`]). Until P6 removes Python, that is
//! the only safe arrangement.
//!
//! What is reproduced, from `CooldownStore.record_hit`:
//!
//! * the escalation ladder `60s → 120s → … → 24h` ([`crate::store::LADDER_MS`],
//!   the same table the Rust ledger uses);
//! * `Retry-After` raises the pause to at least what the platform asked for,
//!   capped at the ladder ceiling;
//! * a strike older than 48 h is dropped before escalating;
//! * the Meta family (instagram/facebook/threads/messenger) shares one pool, and
//!   cooling a sibling only ever *extends* its window;
//! * the file is `json.dumps(payload, indent=2)` — Python's separators, no
//!   trailing newline, `ensure_ascii` default (so a non-ASCII reason is escaped);
//! * the write is atomic and owner-only, like every other document this engine
//!   writes.
//!
//! What is deliberately *not* reproduced: `note_success`'s decay. It is a
//! best-effort counter bump with no safety consequence, and the Rust publish path
//! does not call it yet — a clean publish leaves the record exactly as it was,
//! which is the conservative direction.

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde_json::{json, Map, Value};

use crate::store::{ladder_pause_ms, StoreError};

/// The zone the shipped engine's `datetime.now()` uses.
///
/// Python honours `TZ` (after `tzset()`); jiff's `TimeZone::system()` reads
/// `/etc/localtime` and ignores it. A CI runner is `Etc/UTC` while the capture
/// pinned `TZ=America/Denver`, so a cooldown stamp rendered in the system zone
/// would carry a different offset than the shipped engine's.
#[must_use]
pub fn local_zone() -> jiff::tz::TimeZone {
    std::env::var("TZ")
        .ok()
        .map(|name| name.trim().trim_start_matches(':').to_owned())
        .filter(|name| !name.is_empty())
        .and_then(|name| jiff::tz::TimeZone::get(&name).ok())
        .unwrap_or_else(jiff::tz::TimeZone::system)
}

/// The file name the Python cooldown store persists under the config dir.
pub const COOLDOWN_FILE_NAME: &str = "rate_cooldowns.json";

/// `_STRIKE_DECAY_S`: a strike older than this is dropped before escalating.
pub const STRIKE_DECAY_MS: i64 = 48 * 60 * 60 * 1000;

/// `_FAMILY_BY_PLATFORM`: platforms that share one upstream rate pool.
const FAMILY_BY_PLATFORM: [(&str, &str); 4] = [
    ("instagram", "meta"),
    ("facebook", "meta"),
    ("threads", "meta"),
    ("messenger", "meta"),
];

/// The longest `last_reason` the Python store keeps (`reason[:300]`).
const MAX_REASON_CHARS: usize = 300;

/// The longest sibling reason the Python store keeps (`reason[:200]`).
const MAX_SIBLING_REASON_CHARS: usize = 200;

/// The family `platform` belongs to, or the platform itself.
#[must_use]
pub fn family_for(platform: &str) -> &str {
    FAMILY_BY_PLATFORM
        .iter()
        .find(|(member, _)| *member == platform)
        .map_or(platform, |(_, family)| *family)
}

/// Every platform in `family`, in the Python dict's insertion order.
#[must_use]
pub fn family_members(family: &str) -> Vec<&'static str> {
    FAMILY_BY_PLATFORM
        .iter()
        .filter(|(_, name)| *name == family)
        .map(|(member, _)| *member)
        .collect()
}

/// The pause a strike count earns: `pause_for_strikes(strikes)`.
///
/// Python's ladder is the same table the Rust ledger uses, so this delegates
/// rather than carrying a second copy.
#[must_use]
pub fn pause_for_strikes(strikes: u32) -> i64 {
    ladder_pause_ms(strikes.max(1))
}

/// What one recorded hit did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitRecorded {
    /// The pause applied, in milliseconds.
    pub pause_ms: i64,
    /// The strike count after this hit.
    pub strikes: u32,
    /// The instant the platform may post again.
    pub until_ms: i64,
    /// Platforms whose window this hit extended (the Meta family), excluding
    /// the one that was hit.
    pub cooled_siblings: Vec<String>,
}

/// The cooldown ledger, as a value.
///
/// Loaded once, mutated in memory, written atomically — the same shape as the
/// Python store, so a caller can record several hits in one run without
/// re-reading the file between them.
#[derive(Debug, Clone, Default)]
pub struct CooldownLedger {
    records: Map<String, Value>,
}

impl CooldownLedger {
    /// An empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Read `rate_cooldowns.json` from `dir`.
    ///
    /// A missing file is an empty ledger; an unreadable or non-object file is
    /// also empty, exactly as `CooldownStore._load` treats it (it logs and starts
    /// with no cooldowns rather than raising). That is the *read* half of the
    /// Python contract and it is deliberately lenient: a corrupt cooldown file
    /// must not stop a publish, because the Rust ledger still paces it.
    #[must_use]
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(COOLDOWN_FILE_NAME);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::new();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(records)) => Self { records },
            _ => Self::new(),
        }
    }

    /// The record for `platform`, if any.
    #[must_use]
    pub fn record(&self, platform: &str) -> Option<&Value> {
        self.records.get(platform)
    }

    /// The strike count recorded for `platform` (0 when absent).
    #[must_use]
    pub fn strikes(&self, platform: &str) -> u32 {
        self.record(platform)
            .and_then(|record| record.get("strikes"))
            .and_then(Value::as_u64)
            .map_or(0, |value| u32::try_from(value).unwrap_or(u32::MAX))
    }

    /// `record_hit(platform, retry_after_s=…, reason=…)`.
    ///
    /// `now_ms` is the caller's clock (the Python store reads `time.time()`; the
    /// Rust engine takes the instant so a test can pin it).
    pub fn record_hit(
        &mut self,
        platform: &str,
        now_ms: i64,
        retry_after_ms: Option<i64>,
        reason: &str,
    ) -> HitRecorded {
        let mut strikes = self.strikes(platform);
        // Drop stale strikes before escalating: a hit older than 48 h does not
        // count toward the ladder.
        if let Some(last_hit) = self
            .record(platform)
            .and_then(|record| record.get("last_hit_iso"))
            .and_then(Value::as_str)
            .and_then(parse_iso_ms)
        {
            if now_ms.saturating_sub(last_hit) > STRIKE_DECAY_MS {
                strikes = 0;
            }
        }
        strikes = strikes.saturating_add(1);
        let mut pause = pause_for_strikes(strikes);
        let cap = ladder_pause_ms(u32::MAX);
        if let Some(requested) = retry_after_ms {
            if requested > pause {
                pause = requested.min(cap);
            }
        }
        let until_ms = now_ms.saturating_add(pause);
        let until_iso = iso_from_ms(until_ms);
        let last_hit_iso = iso_from_ms(now_ms);
        let last_reason: String = reason.chars().take(MAX_REASON_CHARS).collect();

        let mut entry = Map::new();
        entry.insert("strikes".to_owned(), json!(strikes));
        entry.insert("until_iso".to_owned(), json!(until_iso));
        entry.insert("last_hit_iso".to_owned(), json!(last_hit_iso));
        entry.insert("last_reason".to_owned(), json!(last_reason));
        entry.insert("clean_publishes_since_hit".to_owned(), json!(0));
        self.records
            .insert(platform.to_owned(), Value::Object(entry));

        // Cool the whole upstream family, and only ever EXTEND a sibling: a
        // short strike on one member must not cut short a longer window a
        // sibling already earned.
        let mut cooled_siblings = Vec::new();
        let family = family_for(platform).to_owned();
        for member in family_members(&family) {
            if member == platform {
                continue;
            }
            let existing_until = self
                .record(member)
                .and_then(|record| record.get("until_iso"))
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
                .unwrap_or(0);
            if existing_until >= until_ms {
                continue;
            }
            let sibling_reason: String = format!("family cooldown via {platform}: {reason}")
                .chars()
                .take(MAX_SIBLING_REASON_CHARS)
                .collect();
            let mut sibling = self
                .record(member)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            sibling.insert("until_iso".to_owned(), json!(until_iso));
            sibling.insert("last_reason".to_owned(), json!(sibling_reason));
            self.records
                .insert(member.to_owned(), Value::Object(sibling));
            cooled_siblings.push(member.to_owned());
        }

        HitRecorded {
            pause_ms: pause,
            strikes,
            until_ms,
            cooled_siblings,
        }
    }

    /// The document as Python writes it: `json.dumps(payload, indent=2)`.
    ///
    /// `ensure_ascii` stays at its default, so a non-ASCII reason is escaped —
    /// the same bytes the Python store would write for the same record.
    #[must_use]
    pub fn to_python_json(&self) -> String {
        xpst_config::output::python_pretty_json(&Value::Object(self.records.clone()))
    }

    /// Write the ledger to `dir/rate_cooldowns.json`, atomically and 0600.
    pub fn save(&self, dir: &Path) -> Result<PathBuf, StoreError> {
        let path = dir.join(COOLDOWN_FILE_NAME);
        let text = self.to_python_json();
        xpst_state::store::write_atomic_bytes(&path, text.as_bytes())?;
        Ok(path)
    }
}

/// `datetime.fromtimestamp(ms/1000).isoformat()` — a naive local instant.
///
/// Python's `datetime.fromtimestamp` returns a NAIVE datetime in the machine's
/// zone, and `isoformat()` renders it with no offset. The Rust engine renders the
/// same wall clock in the system zone, which is what makes the two files agree on
/// a machine whose `TZ` both processes share.
///
/// The offset is appended explicitly rather than left to `%:z`: a naive stamp is
/// what Python writes, and the read-only view ([`crate::cooldowns::report`])
/// reads a naive stamp as UTC — so writing one without an offset would make the
/// Rust engine's own report disagree with the file it just wrote.
#[must_use]
pub fn iso_from_ms(ms: i64) -> String {
    let Ok(stamp) = Timestamp::from_millisecond(ms) else {
        return String::new();
    };
    let zoned = stamp.to_zoned_datetime(local_zone());
    let offset = zoned.strftime("%:z").to_string();
    if zoned.subsec_nanosecond() / 1_000 == 0 {
        format!("{}{offset}", zoned.strftime("%Y-%m-%dT%H:%M:%S"))
    } else {
        format!("{}{offset}", zoned.strftime("%Y-%m-%dT%H:%M:%S%.6f"))
    }
}

/// `datetime.fromisoformat(text).timestamp()` in milliseconds, or `None`.
///
/// Only the shapes this module writes are accepted (a naive local instant, or an
/// offset-bearing one); anything else is "no usable stamp", which is what the
/// Python store's `except ValueError: return 0.0` means.
#[must_use]
pub fn parse_iso_ms(text: &str) -> Option<i64> {
    let parsed: jiff::civil::DateTime = text.parse().ok()?;
    let zone = local_zone();
    let zoned = zone.to_ambiguous_zoned_datetime(parsed).compatible().ok()?;
    Some(zoned.timestamp().as_millisecond())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xpst-cooldown-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn the_first_strike_is_the_base_pause_and_the_ladder_doubles() {
        assert_eq!(pause_for_strikes(1), 60_000);
        assert_eq!(pause_for_strikes(2), 120_000);
        assert_eq!(pause_for_strikes(3), 240_000);
        assert_eq!(pause_for_strikes(99), 86_400_000, "capped at 24 h");
    }

    #[test]
    fn a_retry_after_raises_the_pause_but_never_past_the_cap() {
        let mut ledger = CooldownLedger::new();
        let hit = ledger.record_hit("bluesky", 1_000_000, Some(600_000), "slow down");
        assert_eq!(hit.pause_ms, 600_000, "Retry-After wins over the ladder");
        let hit = ledger.record_hit("bluesky", 2_000_000, Some(999_999_999), "slow down");
        assert_eq!(hit.pause_ms, 86_400_000, "capped at the ladder ceiling");
    }

    #[test]
    fn a_strike_older_than_48_hours_is_dropped_before_escalating() {
        let mut ledger = CooldownLedger::new();
        ledger.record_hit("bluesky", 0, None, "first");
        assert_eq!(ledger.strikes("bluesky"), 1);
        // 49 hours later: the old strike is stale, so this is strike 1 again.
        let hit = ledger.record_hit("bluesky", 49 * 60 * 60 * 1000, None, "second");
        assert_eq!(hit.strikes, 1);
        assert_eq!(hit.pause_ms, 60_000);
    }

    #[test]
    fn the_meta_family_cools_together_and_only_extends() {
        let mut ledger = CooldownLedger::new();
        // A long window on threads first: it cools the whole family.
        let first = ledger.record_hit("threads", 0, Some(3_600_000), "long");
        assert_eq!(
            first.cooled_siblings,
            vec!["instagram", "facebook", "messenger"]
        );
        // A short strike on instagram must not shorten the family's window.
        let hit = ledger.record_hit("instagram", 1_000, None, "short");
        assert!(
            hit.cooled_siblings.is_empty(),
            "every sibling already had a longer window: {:?}",
            hit.cooled_siblings
        );
        for member in ["threads", "facebook", "messenger"] {
            let until = ledger
                .record(member)
                .and_then(|record| record.get("until_iso"))
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
                .unwrap_or_else(|| panic!("{member} lost its window"));
            assert_eq!(until, 3_600_000, "{member}: the longer window survives");
        }
        // instagram's own record is the short one it just earned.
        let own = ledger
            .record("instagram")
            .and_then(|record| record.get("until_iso"))
            .and_then(Value::as_str)
            .and_then(parse_iso_ms)
            .expect("instagram until");
        assert_eq!(own, 1_000 + 60_000);
    }

    #[test]
    fn a_short_strike_extends_a_sibling_that_had_nothing() {
        let mut ledger = CooldownLedger::new();
        let hit = ledger.record_hit("instagram", 1_000, None, "short");
        assert_eq!(
            hit.cooled_siblings,
            vec!["facebook", "threads", "messenger"]
        );
        for member in ["facebook", "threads", "messenger"] {
            let until = ledger
                .record(member)
                .and_then(|record| record.get("until_iso"))
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
                .unwrap_or_else(|| panic!("{member} was not cooled"));
            assert_eq!(until, 1_000 + 60_000, "{member}");
        }
    }

    #[test]
    fn a_non_meta_platform_cools_nothing_else() {
        let mut ledger = CooldownLedger::new();
        let hit = ledger.record_hit("bluesky", 0, None, "slow down");
        assert!(hit.cooled_siblings.is_empty());
        assert!(ledger.record("x").is_none());
    }

    #[test]
    fn the_written_file_is_pythons_json_and_round_trips() {
        let dir = scratch("write");
        let mut ledger = CooldownLedger::new();
        ledger.record_hit(
            "bluesky",
            1_700_000_000_000,
            Some(30_000),
            "RateLimitExceeded",
        );
        let path = ledger.save(&dir).expect("save");
        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(text.starts_with("{\n  \"bluesky\": {"), "{text}");
        assert!(text.contains("\"strikes\": 1"), "{text}");
        assert!(
            !text.ends_with('\n'),
            "json.dumps writes no trailing newline"
        );
        let reloaded = CooldownLedger::load(&dir);
        assert_eq!(reloaded.strikes("bluesky"), 1);
        assert_eq!(
            reloaded
                .record("bluesky")
                .and_then(|r| r.get("last_reason")),
            Some(&json!("RateLimitExceeded"))
        );
    }

    #[test]
    fn a_corrupt_file_reads_as_empty_rather_than_failing() {
        let dir = scratch("corrupt");
        std::fs::write(dir.join(COOLDOWN_FILE_NAME), "not json").expect("seed");
        let ledger = CooldownLedger::load(&dir);
        assert_eq!(ledger.strikes("bluesky"), 0);
    }

    #[test]
    fn a_reason_is_bounded_at_300_characters() {
        let mut ledger = CooldownLedger::new();
        ledger.record_hit("bluesky", 0, None, &"r".repeat(500));
        let reason = ledger
            .record("bluesky")
            .and_then(|record| record.get("last_reason"))
            .and_then(Value::as_str)
            .expect("reason");
        assert_eq!(reason.chars().count(), 300);
    }

    #[test]
    fn an_iso_stamp_round_trips_through_the_parser() {
        let ms = 1_700_000_000_000;
        let text = iso_from_ms(ms);
        assert_eq!(parse_iso_ms(&text), Some(ms), "{text}");
        assert_eq!(parse_iso_ms("not a date"), None);
    }
}
