//! Per-platform daily caps, enforced in the scheduler path.
//!
//! The cap is the **operator's**, not the platform's. `xpst-limits` already
//! carries the vendor's documented ceiling next to a deliberately lower operator
//! cap, and `config.rate_limits` overrides it; this module is the arithmetic that
//! turns those numbers plus the job ledger into one answer: *may this destination
//! publish now, and if not, when may it?*
//!
//! Three properties are contract:
//!
//! * **Rolling 24 hours, counted from the ledger.** The count is over settled
//!   publishes in the trailing window, read from the durable job records — not
//!   from an in-memory counter and not from a calendar day. A restart therefore
//!   cannot hand the account a fresh budget, and a clock that jumped backwards
//!   cannot either (instants in the future are counted, never dropped).
//! * **A cap defers, it never drops.** A job that would exceed the cap is moved
//!   to the instant the window frees a slot, with the reason recorded. It is
//!   never failed and never silently discarded — the safe direction is "later".
//! * **The operator's number wins, and an unset number is not zero.** A
//!   destination with no configured cap uses the envelope's operator cap; a
//!   configured `0` or negative means "no cap" (the shipped engine's own
//!   convention), never "block everything".
//!
//! Nothing here reads the clock or the filesystem: the caller supplies `now_ms`
//! and the ledger, so the same question has the same answer in two processes.

use std::fmt;

use xpst_limits::{envelope, Platform, DAY_MS};

/// The cap question for one destination.
#[derive(Debug, Clone, Copy)]
pub struct CapRequest {
    pub platform: Platform,
    /// The caller's clock, milliseconds since the Unix epoch.
    pub now_ms: i64,
    /// The operator's configured cap for this destination, when one is set.
    /// `None` uses the envelope's operator cap; `Some(0)` or a negative value
    /// means "no cap".
    pub configured_cap: Option<i64>,
}

impl CapRequest {
    #[must_use]
    pub fn new(platform: Platform, now_ms: i64) -> Self {
        Self {
            platform,
            now_ms,
            configured_cap: None,
        }
    }

    #[must_use]
    pub fn with_configured_cap(mut self, cap: Option<i64>) -> Self {
        self.configured_cap = cap;
        self
    }
}

/// The cap's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapDecision {
    /// Publish now. `used` of `cap` slots are spent in the window.
    Allow { used: u32, cap: u32 },
    /// Wait until `until_ms`, when the oldest counted publish leaves the window.
    /// `used` of `cap` slots are spent now.
    Defer {
        until_ms: i64,
        used: u32,
        cap: u32,
        reason: String,
    },
}

impl CapDecision {
    #[must_use]
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow { .. })
    }

    #[must_use]
    pub fn is_deferred(&self) -> bool {
        matches!(self, Self::Defer { .. })
    }
}

impl fmt::Display for CapDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Allow { used, cap } => write!(f, "ALLOW {used}/{cap}"),
            Self::Defer {
                until_ms,
                used,
                cap,
                reason,
            } => write!(f, "DEFER until_ms={until_ms} {used}/{cap}: {reason}"),
        }
    }
}

/// The effective cap for a destination: the operator's number when set, else
/// the envelope's operator cap. `None` means "no cap".
///
/// A configured `0` or negative value is the shipped engine's "no daily cap"
/// convention (`daily_limit <= 0` never false-blocks), so it maps to `None`
/// rather than to a cap of zero.
#[must_use]
pub fn effective_cap(platform: Platform, configured: Option<i64>) -> Option<u32> {
    match configured {
        Some(value) if value <= 0 => None,
        Some(value) => Some(u32::try_from(value).unwrap_or(u32::MAX)),
        None => Some(envelope(platform).daily_cap),
    }
}

/// Count the publishes inside the trailing 24-hour window.
///
/// `publishes_ms` is every settled publish instant for this destination, from
/// the ledger. An instant in the future is counted (a backwards clock must not
/// hand out a fresh budget); an instant exactly `DAY_MS` old is outside the
/// window, because the window is `(now - DAY_MS, now]`.
#[must_use]
pub fn used_in_window(publishes_ms: &[i64], now_ms: i64) -> u32 {
    let window_start = now_ms.saturating_sub(DAY_MS);
    let count = publishes_ms
        .iter()
        .filter(|instant| **instant > window_start)
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Decide whether a destination may publish now.
///
/// When the cap is spent, the deferral instant is the moment the oldest counted
/// publish leaves the window — the earliest instant a slot genuinely frees,
/// never an arbitrary backoff.
#[must_use]
pub fn evaluate(request: &CapRequest, publishes_ms: &[i64]) -> CapDecision {
    let Some(cap) = effective_cap(request.platform, request.configured_cap) else {
        return CapDecision::Allow { used: 0, cap: 0 };
    };
    let used = used_in_window(publishes_ms, request.now_ms);
    if used < cap {
        return CapDecision::Allow { used, cap };
    }

    // The oldest in-window publish is the one whose expiry frees a slot.
    let window_start = request.now_ms.saturating_sub(DAY_MS);
    let oldest = publishes_ms
        .iter()
        .filter(|instant| **instant > window_start)
        .min()
        .copied()
        .unwrap_or(request.now_ms);
    let until_ms = oldest.saturating_add(DAY_MS);

    CapDecision::Defer {
        until_ms,
        used,
        cap,
        reason: format!(
            "{} daily cap reached ({used} of {cap} in the trailing 24 h); \
             the next slot frees when the oldest publish leaves the window",
            request.platform.as_str()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xpst_limits::HOUR_MS;

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn the_operator_cap_wins_and_zero_means_no_cap() {
        assert_eq!(effective_cap(Platform::X, Some(2)), Some(2));
        assert_eq!(effective_cap(Platform::X, Some(0)), None);
        assert_eq!(effective_cap(Platform::X, Some(-1)), None);
        // No configured value falls back to the envelope's operator cap.
        assert_eq!(
            effective_cap(Platform::X, None),
            Some(envelope(Platform::X).daily_cap)
        );
    }

    #[test]
    fn the_window_is_rolling_and_excludes_the_exact_boundary() {
        let publishes = [NOW - DAY_MS, NOW - HOUR_MS, NOW - 2 * HOUR_MS];
        // The instant exactly 24 h old is outside; the two inside count.
        assert_eq!(used_in_window(&publishes, NOW), 2);
    }

    #[test]
    fn a_future_instant_is_counted_not_dropped() {
        let publishes = [NOW + HOUR_MS];
        assert_eq!(used_in_window(&publishes, NOW), 1);
    }

    #[test]
    fn under_the_cap_allows() {
        let request = CapRequest::new(Platform::X, NOW).with_configured_cap(Some(3));
        let decision = evaluate(&request, &[NOW - HOUR_MS]);
        assert_eq!(decision, CapDecision::Allow { used: 1, cap: 3 });
    }

    #[test]
    fn at_the_cap_defers_to_the_instant_the_oldest_leaves() {
        let oldest = NOW - 20 * HOUR_MS;
        let request = CapRequest::new(Platform::X, NOW).with_configured_cap(Some(2));
        let decision = evaluate(&request, &[oldest, NOW - HOUR_MS]);
        match decision {
            CapDecision::Defer {
                until_ms,
                used,
                cap,
                ..
            } => {
                assert_eq!(used, 2);
                assert_eq!(cap, 2);
                assert_eq!(until_ms, oldest + DAY_MS);
            }
            other => panic!("expected a deferral, got {other}"),
        }
    }

    #[test]
    fn no_cap_always_allows() {
        let request = CapRequest::new(Platform::X, NOW).with_configured_cap(Some(0));
        let many: Vec<i64> = (0..50).map(|index| NOW - index * 60_000).collect();
        assert!(evaluate(&request, &many).is_allowed());
    }
}
