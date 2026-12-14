//! The posting window: `xpst.anti_bot.AntiBotProtection`'s two clock questions.
//!
//! Parity target: `src/xpst/anti_bot.py` — `should_post_now()` and
//! `next_posting_time()`, plus `src/xpst/services/manual_defer.py`'s
//! `_DEFERRABLE_ROUTES` and `posting_pause_reason()`.
//!
//! The window is **not** a publish decision: it decides whether a real run would
//! post now or queue the post for the next opening. A dry run has to say which,
//! because "would post" is not the whole answer — a run at 03:00 produces an
//! identical payload and a different side effect (design §2.5, risk #9).
//!
//! Two rules are contract, not implementation detail:
//!
//! * **The window is 8:00–23:00 local**, half-open (`8 <= hour < 23`). Python
//!   reads the hour off `datetime.now()`, so the machine's zone decides; the
//!   caller supplies the instant and the zone rather than this module reading a
//!   clock, so a test can pin 03:00 and 09:00 without waiting.
//! * **A paused deployment refuses instead of queueing.** `posting_pause_reason`
//!   reads `XPST_POSTING_PAUSED` first and `schedule.posting_paused` second, and
//!   the deferral verdict says `paused: true` with `deferred_would_apply: false`
//!   — the schedule store is never written.

use jiff::civil::DateTime;
use jiff::ZonedDateTime;

/// The first hour a post may go out (inclusive).
pub const WINDOW_OPEN_HOUR: i8 = 8;
/// The first hour a post may NOT go out (exclusive).
pub const WINDOW_CLOSE_HOUR: i8 = 23;

/// The routes the schedule store can represent, and therefore defer.
///
/// `manual_defer._DEFERRABLE_ROUTES`: video, image, carousel and text. A route
/// outside this set (an unimplemented one) is never deferred — there is nothing
/// to queue.
pub const DEFERRABLE_ROUTES: [&str; 4] = ["video", "image", "carousel", "text"];

/// `_TRUE_SPELLINGS` from `manual_defer.py`.
const TRUE_SPELLINGS: [&str; 4] = ["1", "true", "yes", "on"];

/// The zone the shipped engine's `datetime.now()` uses.
///
/// Python's `datetime.now()` is the **local** zone, and CPython honours `TZ`
/// (after `tzset()`); jiff's `TimeZone::system()` reads `/etc/localtime` and
/// ignores `TZ` entirely. A CI runner is `Etc/UTC` while the capture pinned
/// `TZ=America/Denver`, so the two engines disagreed about the hour, the
/// schedule entry's `timezone` and every rendered offset — which is exactly how
/// the deferred rows went red on a UTC runner while passing locally. The
/// capture was removed with the parity harness in M0.2; the `TZ` handling is
/// kept because it is the shipped engine's behaviour.
///
/// `TZ` wins when it names a zone the database knows; an unset or unknown `TZ`
/// falls back to the system zone, which is what `tzset()` does.
#[must_use]
pub fn local_zone() -> jiff::tz::TimeZone {
    std::env::var("TZ")
        .ok()
        .map(|name| name.trim().trim_start_matches(':').to_owned())
        .filter(|name| !name.is_empty())
        .and_then(|name| jiff::tz::TimeZone::get(&name).ok())
        .unwrap_or_else(jiff::tz::TimeZone::system)
}

/// The posting window, evaluated at one instant in one zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostingWindow {
    hour: i8,
}

impl PostingWindow {
    /// The window at `now` in `zone` — `AntiBotProtection().should_post_now()`
    /// with the clock injected.
    #[must_use]
    pub fn at(now: &ZonedDateTime) -> Self {
        Self { hour: now.hour() }
    }

    /// The window at `now` in the machine's zone (`datetime.now()`).
    #[must_use]
    pub fn local(now: jiff::Timestamp) -> Self {
        Self::at(&now.to_zoned_datetime(local_zone()))
    }

    /// The hour the window was evaluated at, for a report that has to explain
    /// itself.
    #[must_use]
    pub const fn hour(self) -> i8 {
        self.hour
    }

    /// `8 <= hour < 23`.
    #[must_use]
    pub const fn is_open(self) -> bool {
        self.hour >= WINDOW_OPEN_HOUR && self.hour < WINDOW_CLOSE_HOUR
    }

    /// `next_posting_time()`: the next instant the window is open.
    ///
    /// Inside the window this is `now`; outside it, 08:00 local today when the
    /// hour is before the opening, else 08:00 local tomorrow. Python builds the
    /// value with `replace(hour=8, minute=0, second=0, microsecond=0)`, so the
    /// seconds and sub-second fields are zeroed and the zone is kept.
    #[must_use]
    pub fn next_opening(self, now: &ZonedDateTime) -> ZonedDateTime {
        if self.is_open() {
            return now.clone();
        }
        let date = if self.hour < WINDOW_OPEN_HOUR {
            now.date()
        } else {
            // `(now + timedelta(days=1)).replace(hour=8, ...)`: tomorrow's date
            // at 08:00. `tomorrow()` is the calendar successor, which is what
            // `timedelta(days=1)` means for a zoned value.
            now.date().tomorrow().unwrap_or_else(|_| now.date())
        };
        let opening = DateTime::new(
            date.year(),
            date.month(),
            date.day(),
            WINDOW_OPEN_HOUR,
            0,
            0,
            0,
        )
        .expect("08:00 is a valid civil time");
        opening
            .to_zoned_datetime(now.time_zone().clone())
            .unwrap_or_else(|_| now.clone())
    }
}

/// `AntiBotProtection.next_posting_time().isoformat()` — the gate's resume instant.
///
/// The shipped `_get_local_time()` returns `datetime.now()` — **naive** — when
/// `XPST_NOW_MS` is unset, and an AWARE local datetime when it is pinned
/// (`pinned.astimezone()`). `upload_to_platform` renders whichever it got with
/// `.isoformat()`, so the shipped sentence is `2026-12-11T08:00:00` with no
/// offset in production and `2026-12-09T08:00:00-07:00` under a pinned clock.
///
/// Rendering the offset unconditionally made the Rust engine's document a
/// different one from the shipped engine's for the same instant — invisible to
/// every batch row, because every batch row pins the clock, which is exactly the
/// condition that makes Python's value aware.
///
/// `pinned` is whether the caller's clock came from `XPST_NOW_MS`.
#[must_use]
pub fn resume_after_isoformat(resume: &ZonedDateTime, pinned: bool) -> String {
    if pinned {
        if resume.subsec_nanosecond() / 1_000 == 0 {
            resume.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
        } else {
            resume.strftime("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
        }
    } else if resume.subsec_nanosecond() / 1_000 == 0 {
        resume.strftime("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        resume.strftime("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

/// What a real run would do instead of publishing right now.
///
/// `_deferral_dry_run_note()`'s two shapes: a paused deployment REFUSES (and
/// queues nothing), an open deployment QUEUES the post for the next opening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferralNote {
    /// `true` only for the paused shape; the queued shape omits the key.
    pub paused: bool,
    /// `true` for the queued shape, `false` for the paused one.
    pub deferred_would_apply: bool,
    /// `"posting_paused"` or `"outside_anti_bot_window"`.
    pub reason: &'static str,
    pub message: String,
}

impl DeferralNote {
    /// The note as the payload carries it, in Python's key order.
    ///
    /// The paused shape is `{paused, deferred_would_apply, reason, message}` and
    /// the queued shape is `{deferred_would_apply, reason, message}` — the
    /// `paused` key is absent, not `false`, because Python builds the two dicts
    /// as two literals.
    #[must_use]
    pub fn to_value(&self) -> xpst_config::Value {
        use xpst_config::output::{boolean, object, string};
        let mut entries = Vec::new();
        if self.paused {
            entries.push(("paused", boolean(true)));
        }
        entries.push(("deferred_would_apply", boolean(self.deferred_would_apply)));
        entries.push(("reason", string(self.reason)));
        entries.push(("message", string(self.message.clone())));
        object(entries)
    }
}

/// The environment variable that pauses posting for one process.
pub const POSTING_PAUSED_ENV: &str = "XPST_POSTING_PAUSED";

/// `posting_pause_reason(config)`: why implicit posting is paused, or `""`.
///
/// The environment variable wins over the config file, and both are read the way
/// Python reads them (`str(...).strip().lower() in {"1","true","yes","on"}` for
/// the env var, `bool(...)` for the config flag).
#[must_use]
pub fn posting_pause_reason(
    env: &dyn Fn(&str) -> Option<String>,
    posting_paused_in_config: bool,
) -> String {
    posting_pause_reason_with(env, posting_paused_in_config, POSTING_PAUSED_ENV)
}

/// [`posting_pause_reason`] with the environment variable named by the caller.
///
/// The shipped engine reads `XPST_POSTING_PAUSED`; a test that has to prove the
/// pause without mutating the process environment (which is shared by every
/// test in the binary) names its own variable instead. The precedence and the
/// spellings are the same either way, so the two cannot drift.
#[must_use]
pub fn posting_pause_reason_with(
    env: &dyn Fn(&str) -> Option<String>,
    posting_paused_in_config: bool,
    env_name: &str,
) -> String {
    let from_env = env(env_name).unwrap_or_default().trim().to_lowercase();
    if TRUE_SPELLINGS.contains(&from_env.as_str()) {
        return format!("{env_name} is set");
    }
    if posting_paused_in_config {
        return "schedule.posting_paused is true in config".to_owned();
    }
    String::new()
}

/// `_deferral_dry_run_note(config, route, now=...)`.
///
/// `None` when a real run would publish immediately: `--now` was passed, the
/// route is not deferrable, or the window is open. Otherwise the note says which
/// of the two things would happen.
#[must_use]
pub fn deferral_note(
    route: &str,
    now_flag: bool,
    window: PostingWindow,
    pause_reason: &str,
) -> Option<DeferralNote> {
    if now_flag {
        return None;
    }
    if !DEFERRABLE_ROUTES.contains(&route) || window.is_open() {
        return None;
    }
    if !pause_reason.is_empty() {
        return Some(DeferralNote {
            paused: true,
            deferred_would_apply: false,
            reason: "posting_paused",
            message: format!(
                "Outside the posting window (8am-11pm) and posting is paused ({pause_reason}): \
                 a real run would REFUSE this post and queue nothing. Use --now to publish \
                 deliberately."
            ),
        });
    }
    Some(DeferralNote {
        paused: false,
        deferred_would_apply: true,
        reason: "outside_anti_bot_window",
        message: "Outside the posting window (8am-11pm): a real run would queue this post to \
                  the schedule store instead of posting now (use --now to force)."
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::tz::TimeZone;

    fn at(hour: i8, minute: i8) -> ZonedDateTime {
        let zone = TimeZone::get("America/Denver").expect("zone");
        DateTime::new(2026, 12, 4, hour, minute, 0, 0)
            .expect("civil")
            .to_zoned_datetime(zone)
            .expect("zoned")
    }

    #[test]
    fn the_window_is_half_open_at_both_ends() {
        assert!(!PostingWindow::at(&at(7, 59)).is_open());
        assert!(PostingWindow::at(&at(8, 0)).is_open());
        assert!(PostingWindow::at(&at(22, 59)).is_open());
        assert!(!PostingWindow::at(&at(23, 0)).is_open());
        assert!(!PostingWindow::at(&at(3, 0)).is_open());
    }

    #[test]
    fn the_next_opening_is_today_before_eight_and_tomorrow_after() {
        let early = at(3, 0);
        let opening = PostingWindow::at(&early).next_opening(&early);
        assert_eq!(opening.date(), early.date());
        assert_eq!(opening.hour(), 8);
        assert_eq!(opening.minute(), 0);

        let late = at(23, 30);
        let opening = PostingWindow::at(&late).next_opening(&late);
        assert_eq!(opening.date(), late.date().tomorrow().expect("tomorrow"));
        assert_eq!(opening.hour(), 8);

        let inside = at(9, 0);
        assert_eq!(PostingWindow::at(&inside).next_opening(&inside), inside);
    }

    #[test]
    fn a_paused_deployment_refuses_instead_of_queueing() {
        let note = deferral_note(
            "video",
            false,
            PostingWindow::at(&at(3, 0)),
            "schedule.posting_paused is true in config",
        )
        .expect("outside the window");
        assert!(note.paused);
        assert!(!note.deferred_would_apply);
        assert_eq!(note.reason, "posting_paused");
        assert!(note.message.contains("REFUSE"));
    }

    #[test]
    fn an_open_deployment_queues() {
        let note = deferral_note("text", false, PostingWindow::at(&at(3, 0)), "")
            .expect("outside the window");
        assert!(!note.paused);
        assert!(note.deferred_would_apply);
        assert_eq!(note.reason, "outside_anti_bot_window");
    }

    #[test]
    fn nothing_is_deferred_inside_the_window_or_with_now() {
        assert!(deferral_note("video", false, PostingWindow::at(&at(9, 0)), "").is_none());
        assert!(deferral_note("video", true, PostingWindow::at(&at(3, 0)), "").is_none());
        // An unimplemented route has nothing to queue.
        assert!(deferral_note("unimplemented", false, PostingWindow::at(&at(3, 0)), "").is_none());
    }

    #[test]
    fn the_pause_reason_prefers_the_environment() {
        let env = |name: &str| (name == "XPST_POSTING_PAUSED").then(|| " TRUE ".to_owned());
        assert_eq!(
            posting_pause_reason(&env, true),
            "XPST_POSTING_PAUSED is set"
        );
        let empty = |_: &str| None;
        assert_eq!(
            posting_pause_reason(&empty, true),
            "schedule.posting_paused is true in config"
        );
        assert_eq!(posting_pause_reason(&empty, false), "");
    }

    #[test]
    fn the_paused_note_carries_the_paused_key_and_the_queued_one_does_not() {
        let paused = deferral_note("video", false, PostingWindow::at(&at(3, 0)), "paused")
            .expect("note")
            .to_value();
        let keys: Vec<String> = paused
            .as_mapping()
            .expect("mapping")
            .iter()
            .map(|(key, _)| key.as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            keys,
            vec!["paused", "deferred_would_apply", "reason", "message"]
        );

        let queued = deferral_note("video", false, PostingWindow::at(&at(3, 0)), "")
            .expect("note")
            .to_value();
        let keys: Vec<String> = queued
            .as_mapping()
            .expect("mapping")
            .iter()
            .map(|(key, _)| key.as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(keys, vec!["deferred_would_apply", "reason", "message"]);
    }
}
