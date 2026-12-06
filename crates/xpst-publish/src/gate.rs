//! The **claiming** gate a live publish uses: the Rust ledger plus the Python
//! cooldown ledger, written together.
//!
//! Tranche 4's dry run asks the limits policy through
//! [`xpst_limits::LimitsStore::decide`] — the advisory path, which claims
//! nothing — because a dry run must not create or quarantine `rate_limits.json`.
//! A live publish must do the opposite: an ALLOW has to record the publish slot
//! in the same cross-process critical section that granted it, or two processes
//! can both be told there is one slot left.
//!
//! So this gate wraps [`xpst_pipeline::EnvelopeGate`] (which calls
//! `LimitsStore::claim`) and adds the second ledger design §2.2 / risk #7
//! requires: on a rate-limit answer it records the strike in **both**
//! `rate_limits.json` (per account, epoch ms) and `rate_cooldowns.json` (per
//! platform, ISO instants — the file the still-shipped Python engine reads).
//! Writing only the Rust one would leave Python believing the account is clear,
//! and the failure mode of that is "posts twice into a live throttle".
//!
//! A cooldown write that fails is not allowed to lose the deferral the pipeline
//! is about to record: the Rust ledger already has the strike, and the next
//! decision re-reads it. The failure is reported on the gate so a caller can say
//! so, never swallowed silently.

use std::path::{Path, PathBuf};

use xpst_limits::{CooldownLedger, LimitsStore, StoreError};
use xpst_pipeline::gate::{EnvelopeGate, GateDecision, GateRequest, LimitsGate};

/// The live gate: claiming, dual-ledger.
pub struct DualLedgerGate {
    inner: EnvelopeGate,
    config_dir: PathBuf,
    /// The Python-schema ledger, loaded once and written after each hit.
    cooldowns: CooldownLedger,
    /// The last cooldown write failure, if any.
    cooldown_write_error: Option<String>,
    /// Every rate limit this gate recorded, for the report.
    recorded: Vec<RecordedHit>,
}

/// One rate limit the gate recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedHit {
    pub platform: String,
    pub pause_ms: i64,
    pub strikes: u32,
    pub until_ms: i64,
    /// Platforms whose window this hit extended (the Meta family).
    pub cooled_siblings: Vec<String>,
}

impl DualLedgerGate {
    /// Open both ledgers in `dir`.
    ///
    /// The Rust ledger is created if absent (a live run must be able to pace
    /// itself); the Python one is read if present and written on the first hit.
    pub fn open_at(dir: impl AsRef<Path>, now_ms: i64) -> Result<Self, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        Ok(Self {
            inner: EnvelopeGate::open_at(&dir, now_ms)?,
            cooldowns: CooldownLedger::load(&dir),
            config_dir: dir,
            cooldown_write_error: None,
            recorded: Vec::new(),
        })
    }

    /// The Rust ledger underneath.
    #[must_use]
    pub fn store(&self) -> &LimitsStore {
        self.inner.store()
    }

    /// The Python-schema ledger underneath.
    #[must_use]
    pub fn cooldowns(&self) -> &CooldownLedger {
        &self.cooldowns
    }

    /// Every rate limit this gate recorded, in order.
    #[must_use]
    pub fn recorded(&self) -> &[RecordedHit] {
        &self.recorded
    }

    /// The last cooldown write failure, if any.
    #[must_use]
    pub fn cooldown_write_error(&self) -> Option<&str> {
        self.cooldown_write_error.as_deref()
    }

    /// The Python-schema cooldown record for `platform`, as the shipped
    /// `CooldownStore` renders it (`strikes`, `until_iso`, `last_hit_iso`,
    /// `last_reason`, `clean_publishes_since_hit`).
    ///
    /// The live report's pacing deferral carries this record's `until_iso` as
    /// its `resume_after` — the shipped `upload_to_platform` cooldown branch
    /// builds `datetime.fromtimestamp(now + remaining_s).isoformat(timespec=
    /// "seconds")`, which is the same instant the ledger stores.
    #[must_use]
    pub fn cooldown_record(&self, platform: &str) -> Option<&serde_json::Value> {
        self.cooldowns.record(platform)
    }
}

impl LimitsGate for DualLedgerGate {
    fn check(&mut self, request: &GateRequest<'_>) -> GateDecision {
        self.inner.check(request)
    }

    fn note_rate_limit(
        &mut self,
        platform: &str,
        account: &str,
        at_ms: i64,
        retry_after_ms: Option<i64>,
        detail: &str,
    ) {
        // The Rust ledger first: it is the one this engine paces from.
        self.inner
            .note_rate_limit(platform, account, at_ms, retry_after_ms, detail);
        // Then the Python schema, so the shipped engine sees the same pause.
        let hit = self
            .cooldowns
            .record_hit(platform, at_ms, retry_after_ms, detail);
        if let Err(error) = self.cooldowns.save(&self.config_dir) {
            self.cooldown_write_error = Some(error.to_string());
        }
        self.recorded.push(RecordedHit {
            platform: platform.to_owned(),
            pause_ms: hit.pause_ms,
            strikes: hit.strikes,
            until_ms: hit.until_ms,
            cooled_siblings: hit.cooled_siblings,
        });
    }

    fn cooldown_record(&self, platform: &str) -> Option<serde_json::Value> {
        self.cooldowns.record(platform).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xpst_limits::Platform;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xpst-gate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn an_allow_claims_a_slot_in_the_rust_ledger() {
        let dir = scratch("allow");
        let mut gate = DualLedgerGate::open_at(&dir, 1_000).expect("open");
        let decision = gate.check(&GateRequest {
            platform: "bluesky",
            account: "default",
            now_ms: 1_000,
            asset: Some("hash"),
        });
        assert!(decision.is_allowed(), "{decision:?}");
        let text = std::fs::read_to_string(dir.join("rate_limits.json")).expect("ledger");
        assert!(text.contains("bluesky|default"), "{text}");
        assert!(
            !dir.join("rate_cooldowns.json").exists(),
            "an allow must not write the cooldown ledger"
        );
    }

    #[test]
    fn a_rate_limit_writes_both_ledgers() {
        let dir = scratch("hit");
        let mut gate = DualLedgerGate::open_at(&dir, 1_000).expect("open");
        gate.note_rate_limit(
            "bluesky",
            "default",
            1_000,
            Some(30_000),
            "RateLimitExceeded",
        );
        let rust = std::fs::read_to_string(dir.join("rate_limits.json")).expect("rust ledger");
        assert!(rust.contains("bluesky|default"), "{rust}");
        let python =
            std::fs::read_to_string(dir.join("rate_cooldowns.json")).expect("python ledger");
        assert!(python.contains("\"bluesky\""), "{python}");
        assert!(python.contains("\"strikes\": 1"), "{python}");
        assert!(python.contains("RateLimitExceeded"), "{python}");
        let recorded = gate.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].pause_ms, 60_000,
            "the ladder's first strike is 60 s, which is longer than this Retry-After"
        );
        assert_eq!(recorded[0].strikes, 1);
        assert!(gate.cooldown_write_error().is_none());
    }

    #[test]
    fn the_python_ledger_is_readable_by_the_shipped_view() {
        let dir = scratch("view");
        let now_ms = 1_700_000_000_000;
        let mut gate = DualLedgerGate::open_at(&dir, now_ms).expect("open");
        gate.note_rate_limit("bluesky", "default", now_ms, None, "slow down");
        // The read-only view `doctor`/`health` serve must see the pause.
        let report = xpst_limits::cooldown_report(
            Some(&dir.join("rate_cooldowns.json")),
            jiff::Timestamp::from_millisecond(now_ms + 2_000).expect("stamp"),
        );
        assert_eq!(report["active"], serde_json::json!(["bluesky"]), "{report}");
    }

    #[test]
    fn a_second_hit_escalates_the_ladder_in_both_ledgers() {
        let dir = scratch("escalate");
        let mut gate = DualLedgerGate::open_at(&dir, 1_000).expect("open");
        gate.note_rate_limit("bluesky", "default", 1_000, None, "first");
        gate.note_rate_limit("bluesky", "default", 2_000, None, "second");
        let recorded = gate.recorded();
        assert_eq!(recorded[1].strikes, 2);
        assert_eq!(recorded[1].pause_ms, 120_000);
        let python = std::fs::read_to_string(dir.join("rate_cooldowns.json")).expect("ledger");
        assert!(python.contains("\"strikes\": 2"), "{python}");
    }

    #[test]
    fn a_platform_with_no_envelope_is_refused_without_a_claim() {
        let dir = scratch("unknown");
        let mut gate = DualLedgerGate::open_at(&dir, 1_000).expect("open");
        let decision = gate.check(&GateRequest {
            platform: "myspace",
            account: "default",
            now_ms: 1_000,
            asset: None,
        });
        assert!(
            matches!(decision, GateDecision::Refuse { .. }),
            "{decision:?}"
        );
        let _ = Platform::Bluesky;
    }
}
