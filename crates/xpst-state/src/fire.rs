//! The schedule queue's fire path: `get_due`, `claim_due`, `requeue` and
//! `mark_complete`.
//!
//! Parity target: `ScheduleManager`'s due-processing half in
//! `src/xpst/schedule_manager.py` (`get_due`, `_due_entries`, `claim_due`,
//! `requeue`, `mark_complete`), as reached by `xpst schedule run`.
//!
//! Three behaviours are load-bearing and easy to lose:
//!
//! * **Due is an instant comparison, not a string one.** A stored
//!   `scheduled_time` is UTC (`+00:00`) for anything the engine wrote, but a
//!   legacy entry can be naive local wall clock; both resolve to an instant
//!   before the comparison, so a job scheduled across a DST transition fires
//!   when the user's wall clock reaches it.
//! * **A claim is a lease, not ownership.** `claim_due` moves `pending` →
//!   `processing` under the cross-process lock so cron and a daemon cannot both
//!   post the same entry; `requeue` puts a deferred entry back to `pending`
//!   (G11: an anti-bot deferral is scheduling, not failure).
//! * **A corrupt entry never crashes a tick.** An unparseable `scheduled_time`
//!   is simply not due — the shipped `_entry_instant` returns `None` and the
//!   loop skips it.

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::schedule::{local_zone, with_local_view, PAUSE_LOCK_FILE_NAME, SCHEDULE_FILE_NAME};
use crate::status::parse_instant;
use crate::store::StateError;

/// `ScheduleManager.get_due(now)`: the entries that are due, in store order.
///
/// Read-only: it takes the in-process lock only (the caller is not mutating),
/// and it never writes. A worker that posts must use [`claim_due`].
///
/// **The selection order is the store's own order, and it is not sorted.**
/// `ScheduleManager._due_entries` walks `self._entries` — the array as
/// `schedule.json` holds it — and appends every entry that passes the filter, so
/// two due entries come back in the order they were written, not in
/// `scheduled_time` order. That is the shipped contract; the byte fixture that
/// pinned it (`schedule_run_due_selection_order`, two due entries whose store
/// order is the reverse of their scheduled order) was removed with the parity
/// harness in M0.2, and `due_entries_come_back_in_store_order_not_scheduled_order`
/// is what pins it now. Sorting by `due_at` here would be a
/// different document for the same queue, so the tie-break is *position in the
/// store* — the only stable one, because two entries may share an instant.
///
/// The filter, in order:
///
/// 1. `status == "pending"` — the shipped schema's only due status. A
///    `processing` entry is another worker's lease, and a `completed`/`failed`
///    one is history;
/// 2. `scheduled_time` parses to an instant (a corrupt stamp is skipped, never a
///    crash);
/// 3. that instant is **at or before** `now` — `due_at == now` IS due, because
///    the shipped comparison is `instant <= cutoff`.
///
/// **A paused queue is not a paused entry.** Pausing is a queue-level marker
/// (`schedule.paused.json`), not a per-entry status, and the shipped `get_due`
/// is a read-only view that does not consult it — `claim_due` is what refuses
/// while the marker exists. So [`get_due`] still LISTS the entries of a paused
/// queue, and [`claim_due`] returns nothing for it; the CLI asks the marker
/// first and reports `paused` before either is reached.
#[must_use]
pub fn get_due(dir: &Path, now: jiff::Timestamp) -> Vec<Value> {
    due_entries(&read_entries(dir), now)
        .into_iter()
        .map(with_local_view)
        .collect()
}

/// The due selection over an already-loaded store, in store order.
///
/// Public so a caller that has the entries in hand (a test, or a surface that
/// already read the file) selects with the same rule as [`get_due`] instead of
/// re-deriving it. See [`get_due`] for the order and the boundary.
#[must_use]
pub fn due_entries(entries: &[Value], now: jiff::Timestamp) -> Vec<Value> {
    entries
        .iter()
        .filter(|entry| entry.get("status").and_then(Value::as_str) == Some("pending"))
        .filter(|entry| {
            entry
                .get("scheduled_time")
                .and_then(Value::as_str)
                .and_then(entry_instant)
                .is_some_and(|instant| instant <= now)
        })
        .cloned()
        .collect()
}

/// `ScheduleManager.claim_due(now)`: claim every due entry for this worker.
///
/// Returns the entries THIS worker claimed — the ones it just moved to
/// `processing` — and persists the transition under the cross-process lock. An
/// empty result means another worker claimed them first (or nothing was due);
/// the CLI reports that as `nothing_due` with a note rather than as a failure.
///
/// **The return value is the claimed set, not a re-filter of `pending`.** The
/// shipped `claim_due` returns the `due` list it mutated; re-asking
/// `due_entries` after the write answers `pending`-only and therefore returns
/// nothing, which left `schedule run` reporting `nothing_due` for an entry it
/// had just claimed and stranded that entry in `processing` forever.
///
/// `claimed_at` is the CLAIM instant (`datetime.now(_UTC)`), not the comparison
/// clock: a tick that fires a backlog stamps each entry with when it was taken,
/// so the lease a later `reclaim_stale` measures is real.
pub fn claim_due(dir: &Path, now: jiff::Timestamp) -> Result<Vec<Value>, StateError> {
    if crate::schedule::pause_state(dir)["paused"]
        .as_bool()
        .unwrap_or(false)
    {
        return Ok(Vec::new());
    }
    let lock_path = dir.join(PAUSE_LOCK_FILE_NAME);
    crate::store::with_exclusive_lock(&lock_path, || {
        let mut entries = read_entries(dir);
        let due = due_entries(&entries, now);
        if due.is_empty() {
            return Ok(Vec::new());
        }
        let claimed_at = jiff::Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%dT%H:%M:%S%.6f%:z")
            .to_string();
        let ids: Vec<String> = due
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        let mut claimed: Vec<Value> = Vec::new();
        for entry in &mut entries {
            let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
            if ids.iter().any(|wanted| wanted == id) {
                if let Some(object) = entry.as_object_mut() {
                    object.insert("status".to_string(), json!("processing"));
                    object.insert("claimed_at".to_string(), json!(claimed_at));
                }
                claimed.push(entry.clone());
            }
        }
        write_entries(dir, &entries)?;
        Ok(claimed.into_iter().map(with_local_view).collect())
    })
}

/// `ScheduleManager.requeue(entry_id, next_time, error)`: return a claimed entry
/// to `pending`.
///
/// A deferral is scheduling, not failure: the entry goes back to the queue
/// (optionally with a later `scheduled_time` so it is not due again until the
/// posting window opens) and is never marked `failed`.
pub fn requeue(
    dir: &Path,
    entry_id: &str,
    next_time: Option<jiff::Timestamp>,
    error: Option<&str>,
) -> Result<bool, StateError> {
    let lock_path = dir.join(PAUSE_LOCK_FILE_NAME);
    crate::store::with_exclusive_lock(&lock_path, || {
        let mut entries = read_entries(dir);
        let mut found = false;
        for entry in &mut entries {
            if entry.get("id").and_then(Value::as_str) != Some(entry_id) {
                continue;
            }
            found = true;
            if let Some(object) = entry.as_object_mut() {
                object.insert("status".to_string(), json!("pending"));
                object.remove("claimed_at");
                if let Some(instant) = next_time {
                    // `to_utc(next_time).isoformat()`: Python omits the
                    // fractional part when it is zero, so a window opening at
                    // 15:00:00 renders `2026-12-09T15:00:00+00:00` — not
                    // `…:00.000000+00:00`.
                    let utc = instant.to_zoned_datetime(jiff::tz::TimeZone::UTC);
                    let stamp = if utc.subsec_nanosecond() / 1_000 == 0 {
                        utc.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
                    } else {
                        utc.strftime("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
                    };
                    object.insert("scheduled_time".to_string(), json!(stamp));
                }
                object.insert(
                    "error".to_string(),
                    error.map_or(Value::Null, |text| json!(text)),
                );
            }
        }
        if found {
            write_entries(dir, &entries)?;
        }
        Ok(found)
    })
}

/// `ScheduleManager.mark_complete(entry_id, success, error, post_results)`.
///
/// A success stamps `completed_at` and, for a recurring entry, appends the next
/// occurrence; a failure stamps `failed`. `post_results` is the per-destination
/// document the fire path recorded, so a partial run can be retried by target.
pub fn mark_complete(
    dir: &Path,
    entry_id: &str,
    success: bool,
    error: Option<&str>,
    post_results: Option<Value>,
    now: jiff::Timestamp,
) -> Result<bool, StateError> {
    let lock_path = dir.join(PAUSE_LOCK_FILE_NAME);
    crate::store::with_exclusive_lock(&lock_path, || {
        let mut entries = read_entries(dir);
        let mut found = false;
        let mut next_occurrence: Option<Value> = None;
        for entry in &mut entries {
            if entry.get("id").and_then(Value::as_str) != Some(entry_id) {
                continue;
            }
            found = true;
            let completed_at = now
                .to_zoned_datetime(local_zone())
                .strftime("%Y-%m-%dT%H:%M:%S%.6f")
                .to_string();
            let repeat = entry
                .get("repeat_rule")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(object) = entry.as_object_mut() {
                object.insert(
                    "status".to_string(),
                    json!(if success { "completed" } else { "failed" }),
                );
                object.insert("completed_at".to_string(), json!(completed_at));
                if let Some(text) = error {
                    object.insert("error".to_string(), json!(text));
                }
                if let Some(results) = post_results.clone() {
                    object.insert("post_results".to_string(), results);
                }
            }
            if success {
                if let Some(rule) = repeat {
                    next_occurrence = next_occurrence_entry(entry, &rule);
                }
            }
        }
        if let Some(next) = next_occurrence {
            entries.push(next);
        }
        if found {
            write_entries(dir, &entries)?;
        }
        Ok(found)
    })
}

/// `_create_next_occurrence`: the next entry for a recurring schedule.
///
/// The advance is by *local wall clock* in the entry's own zone and the result
/// is stored as UTC, so a 09:00 daily job keeps firing at 09:00 local across a
/// DST transition instead of drifting by an hour. `monthly` clamps the day to
/// the target month's length.
fn next_occurrence_entry(entry: &Value, rule: &str) -> Option<Value> {
    let raw = entry.get("scheduled_time").and_then(Value::as_str)?;
    let instant = parse_instant(raw)?;
    let zone = entry
        .get("timezone")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .and_then(|name| jiff::tz::TimeZone::get(name).ok())
        .unwrap_or_else(local_zone);
    let current = instant.to_zoned_datetime(zone.clone());
    let next = match rule {
        "daily" => current.checked_add(jiff::Span::new().days(1)).ok()?,
        "weekly" => current.checked_add(jiff::Span::new().weeks(1)).ok()?,
        "monthly" => {
            let mut year = current.year();
            let mut month = current.month() + 1;
            if month > 12 {
                month = 1;
                year += 1;
            }
            let day = clamp_day(current.day(), year, month);
            let time = current.time();
            jiff::civil::Date::new(year, month, day)
                .ok()?
                .at(
                    time.hour(),
                    time.minute(),
                    time.second(),
                    time.subsec_nanosecond(),
                )
                .to_zoned_datetime(zone.clone())
                .ok()?
        }
        _ => return None,
    };
    let operation_id = uuid::Uuid::new_v4().to_string();
    let mut object = Map::new();
    object.insert(
        "id".to_string(),
        json!(uuid::Uuid::new_v4().to_string()[..8].to_string()),
    );
    object.insert("operation_id".to_string(), json!(operation_id.clone()));
    object.insert("idempotency_key".to_string(), json!(operation_id));
    object.insert(
        "video_path".to_string(),
        entry.get("video_path").cloned().unwrap_or(json!("")),
    );
    object.insert(
        "caption".to_string(),
        entry.get("caption").cloned().unwrap_or(json!("")),
    );
    object.insert(
        "per_platform_captions".to_string(),
        entry
            .get("per_platform_captions")
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    object.insert(
        "platforms".to_string(),
        entry.get("platforms").cloned().unwrap_or_else(|| json!([])),
    );
    object.insert(
        "scheduled_time".to_string(),
        json!(next
            .timestamp()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%dT%H:%M:%S%.6f%:z")
            .to_string()),
    );
    object.insert(
        "timezone".to_string(),
        entry.get("timezone").cloned().unwrap_or(json!("")),
    );
    object.insert("status".to_string(), json!("pending"));
    object.insert(
        "created_at".to_string(),
        json!(jiff::Timestamp::now()
            .to_zoned_datetime(local_zone())
            .strftime("%Y-%m-%dT%H:%M:%S%.6f")
            .to_string()),
    );
    object.insert("completed_at".to_string(), Value::Null);
    object.insert("error".to_string(), Value::Null);
    object.insert("post_results".to_string(), json!({}));
    object.insert("repeat_rule".to_string(), json!(rule));
    if let Some(content_type) = entry.get("content_type") {
        object.insert("content_type".to_string(), content_type.clone());
    }
    if let Some(media_paths) = entry.get("media_paths") {
        object.insert("media_paths".to_string(), media_paths.clone());
    }
    Some(Value::Object(object))
}

/// `_clamp_day(day, year, month)`: the largest valid day in that month.
fn clamp_day(day: i8, year: i16, month: i8) -> i8 {
    let max = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap {
                29
            } else {
                28
            }
        }
        _ => 31,
    };
    day.min(max)
}

/// `_entry_instant(raw)`: a stored `scheduled_time` as a UTC instant.
///
/// A naive value is local wall clock (the legacy shape); an aware value keeps
/// its instant. `None` for anything unparseable, so a corrupt entry is skipped
/// rather than crashing the tick.
fn entry_instant(raw: &str) -> Option<jiff::Timestamp> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(instant) = parse_instant(text) {
        // `parse_instant` reads a naive value as UTC; the schedule store reads
        // it as LOCAL wall clock, which is the difference this function exists
        // for.
        if has_offset(text) {
            return Some(instant);
        }
        let civil: jiff::civil::DateTime = text.parse().ok()?;
        return civil
            .to_zoned_datetime(local_zone())
            .ok()
            .map(|zoned| zoned.timestamp());
    }
    None
}

/// Whether an ISO-8601 timestamp carries an explicit offset.
fn has_offset(text: &str) -> bool {
    if text.ends_with('Z') || text.ends_with('z') {
        return true;
    }
    match text.split_once('T') {
        Some((_, tail)) => tail.contains('+') || tail[1..].contains('-'),
        None => false,
    }
}

/// The store's entries, filtered to objects (Python's `_load` does the same).
fn read_entries(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join(SCHEDULE_FILE_NAME))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Array(items) => Some(items),
            _ => None,
        })
        .unwrap_or_default()
        .into_iter()
        .filter(Value::is_object)
        .collect()
}

/// Write the store back with Python's `json.dump(indent=2, ensure_ascii=False)`.
fn write_entries(dir: &Path, entries: &[Value]) -> Result<(), StateError> {
    let path = dir.join(SCHEDULE_FILE_NAME);
    let text = xpst_config::output::python_pretty_json(&Value::Array(entries.to_vec()));
    crate::store::write_atomic_bytes(&path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, status: &str, when: &str) -> Value {
        json!({
            "id": id,
            "status": status,
            "scheduled_time": when,
            "caption": "c",
            "video_path": "",
            "platforms": ["youtube"],
        })
    }

    #[test]
    fn only_pending_entries_at_or_before_now_are_due() {
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let entries = vec![
            entry("past", "pending", "2026-12-01T11:00:00+00:00"),
            entry("exact", "pending", "2026-12-01T12:00:00+00:00"),
            entry("future", "pending", "2026-12-01T13:00:00+00:00"),
            entry("done", "completed", "2026-12-01T10:00:00+00:00"),
            entry("claimed", "processing", "2026-12-01T10:00:00+00:00"),
        ];
        let due = due_entries(&entries, now);
        let ids: Vec<&str> = due
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["past", "exact"]);
    }

    #[test]
    fn a_corrupt_scheduled_time_is_never_due() {
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let entries = vec![entry("broken", "pending", "not-a-time")];
        assert!(due_entries(&entries, now).is_empty());
    }

    // ── `get_due()`'s selection contract ────────────────────────────────────
    //
    // The four properties the card names, each pinned against the shipped
    // `ScheduleManager._due_entries`: store order (not sorted), paused
    // exclusion, the `due_at == now` boundary, and the empty set.

    fn ids(entries: &[Value]) -> Vec<String> {
        entries
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn due_entries_come_back_in_store_order_not_scheduled_order() {
        // The shipped `_due_entries` appends while walking `self._entries`, so
        // the LATER-scheduled entry comes first because it was written first.
        // Sorting by `scheduled_time` would answer `["early", "late"]`.
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let entries = vec![
            entry("late", "pending", "2026-12-01T11:00:00+00:00"),
            entry("early", "pending", "2026-12-01T09:00:00+00:00"),
            entry("same-instant-a", "pending", "2026-12-01T10:00:00+00:00"),
            entry("same-instant-b", "pending", "2026-12-01T10:00:00+00:00"),
        ];
        assert_eq!(
            ids(&due_entries(&entries, now)),
            vec!["late", "early", "same-instant-a", "same-instant-b"],
            "store order is the contract; a tie is broken by position, not by id"
        );
    }

    #[test]
    fn only_pending_entries_are_due() {
        // `status == "pending"` is the only due status: a processing entry is
        // another worker's lease, and a completed/failed one is history.
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let entries = vec![
            entry("pending", "pending", "2020-01-01T00:00:00+00:00"),
            entry("processing", "processing", "2020-01-01T00:00:00+00:00"),
            entry("completed", "completed", "2020-01-01T00:00:00+00:00"),
            entry("failed", "failed", "2020-01-01T00:00:00+00:00"),
        ];
        assert_eq!(ids(&due_entries(&entries, now)), vec!["pending"]);
    }

    #[test]
    fn a_paused_queue_is_listed_by_get_due_but_claimed_by_nobody() {
        // Pausing is a QUEUE marker, not an entry status. The shipped
        // `get_due` is a read-only view and does not consult it, so the entry
        // is still listed; `claim_due` is the gate, and it must take nothing
        // and leave the entry `pending` (a claim that moved it to `processing`
        // would strand it once the operator resumed).
        let dir = scratch("paused-queue");
        seed(
            &dir,
            &[entry("due", "pending", "2020-01-01T00:00:00+00:00")],
        );
        std::fs::write(
            dir.join(crate::schedule::PAUSE_FILE_NAME),
            r#"{"paused_at": "2026-01-01T00:00:00+00:00", "reason": "operator"}"#,
        )
        .expect("pause marker");
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();

        assert_eq!(
            ids(&get_due(&dir, now)),
            vec!["due"],
            "the read-only view still lists a paused queue's entries"
        );
        assert!(
            claim_due(&dir, now).expect("claim").is_empty(),
            "a paused queue claims nothing"
        );
        assert_eq!(
            status_of(&dir, "due"),
            "pending",
            "the refused claim must not have moved the entry"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_entry_due_exactly_now_is_due() {
        // The shipped comparison is `instant <= cutoff`, so the boundary is
        // INCLUSIVE. A `<` here would delay every entry by one tick.
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let entries = vec![
            entry(
                "one-microsecond-late",
                "pending",
                "2026-12-01T12:00:00.000001+00:00",
            ),
            entry("exactly-now", "pending", "2026-12-01T12:00:00+00:00"),
            entry(
                "one-microsecond-early",
                "pending",
                "2026-12-01T11:59:59.999999+00:00",
            ),
        ];
        assert_eq!(
            ids(&due_entries(&entries, now)),
            vec!["exactly-now", "one-microsecond-early"]
        );
    }

    #[test]
    fn an_empty_store_selects_nothing() {
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        assert!(due_entries(&[], now).is_empty());
        // …and a store whose every entry is ineligible is the same answer.
        let entries = vec![
            entry("future", "pending", "2099-01-01T00:00:00+00:00"),
            entry("done", "completed", "2020-01-01T00:00:00+00:00"),
        ];
        assert!(due_entries(&entries, now).is_empty());
    }

    #[test]
    fn get_due_reads_the_store_and_appends_the_local_view() {
        // The file-backed entry point: the same selection, plus the
        // `scheduled_time_local` rendering the shipped `_with_local_view` adds.
        let dir = scratch("get-due");
        seed(
            &dir,
            &[
                entry("due", "pending", "2020-01-01T00:00:00+00:00"),
                entry("future", "pending", "2099-01-01T00:00:00+00:00"),
                entry("paused", "paused", "2020-01-01T00:00:00+00:00"),
            ],
        );
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let due = get_due(&dir, now);
        assert_eq!(ids(&due), vec!["due"]);
        assert!(
            due[0].get("scheduled_time_local").is_some(),
            "the local view is part of the document: {due:?}"
        );
        // A read-only view: the store is byte-identical afterwards.
        let before = std::fs::read_to_string(dir.join(SCHEDULE_FILE_NAME)).expect("store");
        let _ = get_due(&dir, now);
        let after = std::fs::read_to_string(dir.join(SCHEDULE_FILE_NAME)).expect("store");
        assert_eq!(before, after, "get_due must not write");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_naive_time_is_read_as_local_wall_clock() {
        // Under TZ=UTC a naive stamp is its own instant; the point of the test
        // is that the naive branch is taken at all (an aware stamp would be
        // read as UTC by `parse_instant`).
        let naive = entry_instant("2026-12-01T12:00:00");
        assert!(naive.is_some());
        assert!(has_offset("2026-12-01T12:00:00+00:00"));
        assert!(!has_offset("2026-12-01T12:00:00"));
    }

    #[test]
    fn the_monthly_clamp_follows_the_calendar() {
        assert_eq!(clamp_day(31, 2026, 2), 28);
        assert_eq!(clamp_day(31, 2028, 2), 29);
        assert_eq!(clamp_day(31, 2026, 4), 30);
        assert_eq!(clamp_day(15, 2026, 4), 15);
    }

    // ── The fire path: claim → mark_complete / requeue ──────────────────────
    //
    // These three tests are the ones that fail on the pre-fix tree: `claim_due`
    // returned a re-filter of `pending` (always empty after the write), so
    // `schedule run` reported `nothing_due` for an entry it had just claimed and
    // left it in `processing` forever.

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xpst-fire-{name}-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn seed(dir: &Path, entries: &[Value]) {
        write_entries(dir, entries).expect("seed the store");
    }

    fn status_of(dir: &Path, id: &str) -> String {
        read_entries(dir)
            .into_iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
            .and_then(|entry| {
                entry
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_claim_returns_the_entries_it_claimed() {
        let dir = scratch("claim");
        seed(
            &dir,
            &[
                entry("due", "pending", "2020-01-01T00:00:00+00:00"),
                entry("future", "pending", "2099-01-01T00:00:00+00:00"),
            ],
        );
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let claimed = claim_due(&dir, now).expect("claim");
        let ids: Vec<&str> = claimed
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["due"], "the claim must return what it took");
        // …and the store agrees: the entry is processing, the future one is not.
        assert_eq!(status_of(&dir, "due"), "processing");
        assert_eq!(status_of(&dir, "future"), "pending");
        // A second worker finds nothing left to claim.
        assert!(claim_due(&dir, now).expect("second claim").is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_claimed_entry_can_be_marked_complete() {
        let dir = scratch("complete");
        seed(
            &dir,
            &[entry("due", "pending", "2020-01-01T00:00:00+00:00")],
        );
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let claimed = claim_due(&dir, now).expect("claim");
        assert_eq!(claimed.len(), 1);
        assert!(mark_complete(&dir, "due", true, None, Some(json!({})), now).expect("complete"));
        assert_eq!(status_of(&dir, "due"), "completed");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_claimed_entry_can_be_requeued() {
        let dir = scratch("requeue");
        seed(
            &dir,
            &[entry("due", "pending", "2020-01-01T00:00:00+00:00")],
        );
        let now = "2026-12-01T12:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        assert_eq!(claim_due(&dir, now).expect("claim").len(), 1);
        let resume = "2026-12-02T08:00:00+00:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        assert!(requeue(&dir, "due", Some(resume), Some("deferred")).expect("requeue"));
        let stored = read_entries(&dir)
            .into_iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some("due"))
            .expect("the entry survives");
        assert_eq!(stored["status"], json!("pending"));
        // `to_utc(next_time).isoformat()`: Python omits a zero fractional part,
        // so a whole-second instant renders without `.000000`.
        assert_eq!(stored["scheduled_time"], json!("2026-12-02T08:00:00+00:00"));
        assert_eq!(stored["error"], json!("deferred"));
        assert!(stored.get("claimed_at").is_none(), "the lease is released");
        std::fs::remove_dir_all(&dir).ok();
    }
}
