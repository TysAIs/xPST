//! `xpst_followers` — follower counts per platform from the stored snapshots.
//!
//! Parity target: `_handle_followers()` over
//! `xpst.analytics_store.AnalyticsStore.latest_followers` /
//! `follower_history`. The ledger is `<config dir>/analytics.db` — the same
//! SQLite file `best-time` reads, never a hardcoded home path.
//!
//! `AnalyticsStore.__init__` creates the file and applies the schema, so a
//! fresh profile answers `{total_followers: 0, platform_count: 0, platforms: []}`
//! rather than an error; `Store::open` does the same here.
//!
//! `growth` is `count - history[0].count` over the last seven snapshots, and it
//! is `0` when fewer than two exist — "no history" is not "no growth", but the
//! shipped handler reports both as `0`, so this does too.

use std::path::Path;

use xpst_config::output::{array, integer, object, string};
use xpst_config::Value;

/// The number of snapshots the handler keeps per platform.
const HISTORY_LIMIT: u32 = 7;

/// `_handle_followers()`'s payload.
///
/// `read_only` opens an existing ledger without creating or migrating it; a
/// profile with no `analytics.db` then answers the empty document instead of
/// materialising one. The shipped handler's `AnalyticsStore.__init__` creates
/// the file, which is a write a read-only server must not perform.
pub fn payload(db: &Path, read_only: bool) -> Result<Value, String> {
    let store = if read_only {
        match xpst_store::Store::open_read_only(db) {
            Ok(store) => store,
            Err(xpst_store::StoreError::NotFound(_)) => return Ok(empty_payload()),
            Err(error) => return Err(error.to_string()),
        }
    } else {
        xpst_store::Store::open(db).map_err(|error| error.to_string())?
    };
    let latest = store
        .latest_followers()
        .map_err(|error| error.to_string())?;

    let mut platforms: Vec<Value> = Vec::new();
    let mut total: i64 = 0;
    // `sorted(latest.items())` — the map is already ordered by platform.
    for (platform, (count, captured_at)) in latest {
        let history = store
            .follower_history(&platform, HISTORY_LIMIT)
            .map_err(|error| error.to_string())?;
        let growth = if history.len() >= 2 {
            count - history[0].0
        } else {
            0
        };
        total += count;
        platforms.push(object(vec![
            ("platform", string(platform)),
            ("count", integer(count)),
            ("growth", integer(growth)),
            ("last_updated", string(captured_at)),
            (
                "history",
                array(
                    history
                        .into_iter()
                        .map(|(count, captured_at)| {
                            object(vec![
                                ("count", integer(count)),
                                ("captured_at", string(captured_at)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ]));
    }

    Ok(object(vec![
        ("total_followers", integer(total)),
        ("platform_count", integer(platforms.len() as i64)),
        ("platforms", array(platforms)),
    ]))
}

/// The document a profile with no ledger answers: zeroes, not an error.
///
/// `AnalyticsStore.__init__` creates the file and applies the schema, so the
/// shipped handler answers this shape for a fresh profile. A read-only server
/// cannot create the file, so it answers the same document from the absence.
fn empty_payload() -> Value {
    object(vec![
        ("total_followers", integer(0)),
        ("platform_count", integer(0)),
        ("platforms", array(Vec::new())),
    ])
}
