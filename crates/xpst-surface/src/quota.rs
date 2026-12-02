//! The per-platform upload allowance (`xpst.utils.quota.QuotaManager`).
//!
//! The on-disk `quotas.json` is a *usage ledger* (counters and reset stamps);
//! the limits come from `config.rate_limits`, which is why a pristine profile
//! still reports six platforms — `_apply_config_limits` adds the two the ledger
//! does not carry yet and rewrites the file so it can never contradict config.
//!
//! Three surfaces read this: `xpst quota` (the detailed view), `xpst health`
//! (`get_status()`) and `xpst doctor` (the quota rows). One implementation, so
//! the three cannot disagree about how many uploads are left.
//!
//! The YouTube block is the `videos.insert` bucket (100 calls/day, 1 unit per
//! call) with xPST's own operator cap reported separately, so a low default can
//! never masquerade as the platform ceiling.

use std::path::Path;

use xpst_config::output::{integer, null, object, string};
use xpst_config::Value;

use crate::config_view::ConfigView;

/// `YOUTUBE_UPLOAD_PLATFORM_CEILING_PER_DAY`.
pub const YOUTUBE_CEILING: i64 = 100;
/// `YOUTUBE_UPLOAD_BUCKET_COST_PER_CALL`.
pub const YOUTUBE_COST_PER_CALL: i64 = 1;
/// `YOUTUBE_OTHER_ENDPOINTS_UNITS_PER_DAY`.
pub const YOUTUBE_OTHER_ENDPOINTS: i64 = 10_000;
/// `YOUTUBE_DEFAULT_OPERATOR_CAP_PER_DAY`.
pub const YOUTUBE_DEFAULT_CAP: i64 = 5;
/// `QuotaManager.X_MONTHLY_LIMIT`.
pub const X_MONTHLY_LIMIT: i64 = 1_500;

/// The documented source string the payload carries.
pub const YOUTUBE_SOURCE: &str = "Google YouTube Data API Quota Calculator \
(https://developers.google.com/youtube/v3/determine_quota_cost, last updated 2026-11-12 UTC); \
granular quota buckets since 2026-06-01 per the API revision history";

/// Platforms `_config_limits` governs, in Python's order.
pub const CONFIG_LIMITED: [&str; 6] =
    ["youtube", "instagram", "x", "tiktok", "threads", "facebook"];

/// One `PlatformQuota` row.
#[derive(Debug, Clone)]
pub struct PlatformQuota {
    pub platform: String,
    pub daily_limit: i64,
    pub used_today: i64,
    pub last_reset: String,
    pub hourly_limit: Option<i64>,
    pub used_this_hour: i64,
    pub last_hour_reset: String,
}

impl PlatformQuota {
    /// A fresh row with no usage.
    #[must_use]
    pub fn new(platform: &str, daily_limit: i64) -> Self {
        Self {
            platform: platform.to_string(),
            daily_limit,
            used_today: 0,
            last_reset: String::new(),
            hourly_limit: None,
            used_this_hour: 0,
            last_hour_reset: String::new(),
        }
    }

    /// `PlatformQuota.from_dict`: unknown keys are ignored.
    #[must_use]
    pub fn from_json(platform: &str, data: &Value) -> Self {
        let text = |key: &str| {
            data.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let int = |key: &str| data.get(key).and_then(Value::as_i64);
        Self {
            platform: platform.to_string(),
            daily_limit: int("daily_limit").unwrap_or_default(),
            used_today: int("used_today").unwrap_or_default(),
            last_reset: text("last_reset"),
            hourly_limit: int("hourly_limit"),
            used_this_hour: int("used_this_hour").unwrap_or_default(),
            last_hour_reset: text("last_hour_reset"),
        }
    }

    /// `PlatformQuota.to_dict`, in Python's key order for the ledger write.
    #[must_use]
    pub fn to_json(&self) -> Value {
        object(vec![
            ("platform", string(self.platform.clone())),
            ("daily_limit", integer(self.daily_limit)),
            ("used_today", integer(self.used_today)),
            ("last_reset", string(self.last_reset.clone())),
            ("hourly_limit", self.hourly_limit.map_or_else(null, integer)),
            ("used_this_hour", integer(self.used_this_hour)),
            ("last_hour_reset", string(self.last_hour_reset.clone())),
        ])
    }

    /// `_check_reset`: zero the counters when the period has elapsed.
    pub fn check_reset(&mut self, now: &jiff::ZonedDateTime) {
        if self.last_reset.is_empty() {
            self.last_reset = now.strftime("%Y-%m-%dT%H:%M:%S%.6f").to_string();
        } else if let Ok(previous) = parse_local(&self.last_reset) {
            if now.date() > previous.date() {
                self.used_today = 0;
                self.last_reset = now.strftime("%Y-%m-%dT%H:%M:%S%.6f").to_string();
            }
        }
        if self.hourly_limit.is_some() {
            if self.last_hour_reset.is_empty() {
                self.last_hour_reset = now.strftime("%Y-%m-%dT%H:%M:%S%.6f").to_string();
            } else if let Ok(previous) = parse_local(&self.last_hour_reset) {
                if let Ok(previous) = previous.to_zoned_datetime(now.time_zone().clone()) {
                    let elapsed = now.timestamp().as_second() - previous.timestamp().as_second();
                    if elapsed > 3_600 {
                        self.used_this_hour = 0;
                        self.last_hour_reset = now.strftime("%Y-%m-%dT%H:%M:%S%.6f").to_string();
                    }
                }
            }
        }
    }

    /// `remaining_today()`: `None` when there is no daily cap.
    pub fn remaining_today(&mut self, now: &jiff::ZonedDateTime) -> Option<i64> {
        self.check_reset(now);
        if self.daily_limit <= 0 {
            return None;
        }
        Some((self.daily_limit - self.used_today).max(0))
    }

    /// `remaining_this_hour()`: `None` when there is no hourly cap.
    pub fn remaining_this_hour(&mut self, now: &jiff::ZonedDateTime) -> Option<i64> {
        self.hourly_limit?;
        self.check_reset(now);
        self.hourly_limit
            .map(|limit| (limit - self.used_this_hour).max(0))
    }
}

/// `datetime.fromisoformat` for the naive stamps the ledger carries.
fn parse_local(text: &str) -> Result<jiff::civil::DateTime, ()> {
    text.parse::<jiff::civil::DateTime>().map_err(|_| ())
}

/// The ledger, in insertion order.
#[derive(Debug, Clone)]
pub struct Quotas {
    pub rows: Vec<PlatformQuota>,
}

impl Quotas {
    /// `_load_quotas`: the file, or the four defaults when it is absent/corrupt.
    #[must_use]
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("quotas.json");
        if let Ok(text) = std::fs::read_to_string(&path) {
            // Parsed as YAML (JSON is a subset) so the ledger's key order — the
            // order Python's dict keeps — survives into the payload.
            if let Ok(document) = xpst_config::yaml::from_str(&text) {
                if let Some(map) = document.as_mapping() {
                    let rows: Vec<PlatformQuota> = map
                        .iter()
                        .filter_map(|(name, data)| {
                            Some(PlatformQuota::from_json(name.as_str()?, data))
                        })
                        .collect();
                    if !rows.is_empty() {
                        return Self { rows };
                    }
                }
            }
        }
        Self {
            rows: vec![
                PlatformQuota::new("youtube", YOUTUBE_DEFAULT_CAP),
                PlatformQuota::new("instagram", 5),
                PlatformQuota::new("x", 5),
                PlatformQuota::new("tiktok", 5),
            ],
        }
    }

    /// One row by platform name.
    #[must_use]
    pub fn get(&self, platform: &str) -> Option<&PlatformQuota> {
        self.rows.iter().find(|row| row.platform == platform)
    }

    /// `QuotaManager.get_remaining(platform)`: the daily figure, or `None`.
    ///
    /// `None` covers both "no row for this platform" and "no daily cap", which
    /// is what the shipped `get_remaining(...).get("daily", "N/A")` collapses
    /// into the payload's `null`.
    pub fn remaining_today(&mut self, platform: &str, now: &jiff::ZonedDateTime) -> Option<i64> {
        self.rows
            .iter_mut()
            .find(|row| row.platform == platform)
            .and_then(|row| row.remaining_today(now))
    }

    fn get_mut(&mut self, platform: &str) -> Option<&mut PlatformQuota> {
        self.rows.iter_mut().find(|row| row.platform == platform)
    }

    /// `_apply_config_limits`: config wins, and a change is persisted.
    ///
    /// Returns true when the ledger disagrees with config and the caller must
    /// write it back — the shipped engine's real side effect.
    pub fn apply_config_limits(&mut self, view: &ConfigView) -> bool {
        let mut changed = false;
        for platform in CONFIG_LIMITED {
            let Some(limit) = view.section_int("rate_limits", platform) else {
                continue;
            };
            match self.get_mut(platform) {
                Some(existing) if existing.daily_limit == limit => {}
                Some(existing) => {
                    existing.daily_limit = limit;
                    changed = true;
                }
                None => {
                    self.rows.push(PlatformQuota::new(platform, limit));
                    changed = true;
                }
            }
        }
        changed
    }

    /// `save()`: `json.dumps(data, indent=2)`, owner-only, atomic.
    ///
    /// The ledger keeps the order the platforms were loaded in — Python writes
    /// `self.quotas.items()` — so the file is rendered from the ordered value
    /// type rather than a `serde_json::Map`, which would sort it.
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let mut map = xpst_config::Mapping::new();
        for row in &self.rows {
            map.insert(Value::from(row.platform.clone()), row.to_json());
        }
        let text = xpst_config::output::python_pretty_json_cfg(&Value::Mapping(map));
        write_private(&dir.join("quotas.json"), text.as_bytes())
    }

    /// `QuotaManager.get_status()`: the block `xpst health` reports.
    ///
    /// The reset is applied FIRST (before any field is read) so `used_today`
    /// and `remaining` can never disagree inside one snapshot.
    #[must_use]
    pub fn status(&mut self, now: &jiff::ZonedDateTime) -> Value {
        let mut map = xpst_config::Mapping::new();
        for row in &mut self.rows {
            row.check_reset(now);
            let remaining = row.remaining_today(now);
            map.insert(
                Value::from(row.platform.clone()),
                object(vec![
                    ("daily_limit", integer(row.daily_limit)),
                    ("used_today", integer(row.used_today)),
                    ("remaining", remaining.map_or_else(null, integer)),
                    ("hourly_limit", row.hourly_limit.map_or_else(null, integer)),
                    ("used_this_hour", integer(row.used_this_hour)),
                ]),
            );
        }
        Value::Mapping(map)
    }
}

/// `get_youtube_quota_units()`.
#[must_use]
pub fn youtube_units(used_calls: i64, daily_limit: i64) -> Value {
    let operator_cap = if daily_limit > 0 {
        Some(daily_limit)
    } else {
        None
    };
    let effective_limit = operator_cap.map_or(YOUTUBE_CEILING, |cap| YOUTUBE_CEILING.min(cap));
    object(vec![
        ("bucket", string("videos.insert")),
        ("used_calls", integer(used_calls)),
        ("platform_ceiling_per_day", integer(YOUTUBE_CEILING)),
        (
            "operator_cap_per_day",
            operator_cap.map_or_else(null, integer),
        ),
        ("effective_limit_per_day", integer(effective_limit)),
        (
            "remaining_calls",
            integer((effective_limit - used_calls).max(0)),
        ),
        ("cost_per_call", integer(YOUTUBE_COST_PER_CALL)),
        ("used_units", integer(used_calls * YOUTUBE_COST_PER_CALL)),
        ("total_units", integer(YOUTUBE_CEILING)),
        (
            "remaining_units",
            integer((YOUTUBE_CEILING - used_calls).max(0) * YOUTUBE_COST_PER_CALL),
        ),
        (
            "remaining_uploads",
            integer((effective_limit - used_calls).max(0)),
        ),
        ("cost_per_upload", integer(YOUTUBE_COST_PER_CALL)),
        (
            "other_endpoints_units_per_day",
            integer(YOUTUBE_OTHER_ENDPOINTS),
        ),
        ("source", string(YOUTUBE_SOURCE)),
    ])
}

/// `write_text_atomic` + `chmod 0600`: the ledger holds no secrets, but the
/// shipped writer keeps it owner-only and the mode is part of the contract.
fn write_private(path: &Path, payload: &[u8]) -> Result<(), String> {
    xpst_state::store::write_atomic_bytes(path, payload).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_reset_zeroes_the_daily_counter() {
        let mut row = PlatformQuota::new("youtube", 5);
        row.used_today = 3;
        row.last_reset = "2020-01-01T00:00:00".to_string();
        let now = jiff::ZonedDateTime::now();
        assert_eq!(row.remaining_today(&now), Some(5));
        assert_eq!(row.used_today, 0);
    }

    #[test]
    fn a_same_day_reset_keeps_the_counter() {
        let mut row = PlatformQuota::new("youtube", 5);
        row.used_today = 3;
        row.last_reset = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let now = jiff::ZonedDateTime::now();
        assert_eq!(row.remaining_today(&now), Some(2));
    }

    #[test]
    fn no_daily_cap_reports_unlimited() {
        let mut row = PlatformQuota::new("youtube", 0);
        assert_eq!(row.remaining_today(&jiff::ZonedDateTime::now()), None);
    }

    #[test]
    fn the_youtube_block_carries_the_documented_bucket() {
        let units = youtube_units(2, 5);
        assert_eq!(units.get("bucket"), Some(&string("videos.insert")));
        assert_eq!(units.get("remaining_calls"), Some(&integer(3)));
        assert_eq!(units.get("operator_cap_per_day"), Some(&integer(5)));
    }

    #[test]
    fn a_corrupt_ledger_falls_back_to_the_four_defaults() {
        let dir = std::env::temp_dir().join(format!("xpst-quota-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("quotas.json"), "{not json").unwrap();
        let quotas = Quotas::load(&dir);
        assert_eq!(quotas.rows.len(), 4);
        assert_eq!(quotas.rows[0].platform, "youtube");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_status_block_is_the_five_documented_fields() {
        let mut quotas = Quotas::load(&std::env::temp_dir().join("xpst-quota-none"));
        let status = quotas.status(&jiff::ZonedDateTime::now());
        let youtube = status.get("youtube").expect("youtube row");
        let keys: Vec<&str> = youtube
            .as_mapping()
            .expect("mapping")
            .iter()
            .filter_map(|(key, _)| key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec![
                "daily_limit",
                "used_today",
                "remaining",
                "hourly_limit",
                "used_this_hour"
            ]
        );
    }
}
