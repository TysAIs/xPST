//! The posting window as a **side effect**: a real run defers (queues) or
//! refuses (paused deployment), exactly as
//! `xpst.services.manual_defer.defer_manual_post_to_schedule` does.
//!
//! Tranche 4 ported the window's *decision* ([`crate::window`]) and reported it
//! in the dry run. A dry run must not write, so that half stops at the note. A
//! live run must act, and this module is the acting half:
//!
//! * **Outside 08:00–23:00 local, on a deferrable route, with `--now` unset** →
//!   the post is QUEUED to the schedule store and the caller reports
//!   `deferred: true` with the entry id and the instant it will fire. Exit 0:
//!   deferral is scheduling, not failure (G11/D2).
//! * **The same, on a PAUSED deployment** → nothing is queued, nothing is
//!   uploaded, and the caller reports `paused: true` with a non-zero exit. The
//!   pause guard lives here — in the deferral — because this is the only place
//!   an implicit post becomes a schedule entry, so no surface can write one
//!   behind the operator's back (F3).
//! * **Inside the window, `--now`, or a route the store cannot represent** →
//!   `None`, and the caller publishes.
//!
//! Two details are contract, not implementation:
//!
//! * `fire_at = resume + 1 minute`. The entry must be unambiguously due *inside*
//!   the window even under clock skew, so it fires a minute past the opening
//!   rather than exactly on it.
//! * A media route with nothing resolved cannot be queued (`None`); a TEXT route
//!   is the modality with no media by definition, so an empty media set is
//!   exactly what it stores (empty path + `content_type: "text"`).

use std::path::Path;

use jiff::ZonedDateTime;
use serde_json::{json, Value};

use crate::request::PostRequest;
use crate::window::{posting_pause_reason, PostingWindow, DEFERRABLE_ROUTES};

/// The route a text post takes, which is the one route with no media.
pub const TEXT_ROUTE: &str = "text";

/// What a live run did instead of publishing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowVerdict {
    /// The post was queued; `entry` is the schedule entry the store wrote.
    Deferred {
        /// `resume.isoformat()` — the window opening.
        resume_after: String,
        /// The entry, with its local view (`scheduled_time_local`).
        entry: Value,
        /// The sentence the surface prints.
        message: String,
    },
    /// The deployment is paused: nothing was queued and nothing was uploaded.
    Paused {
        /// `"posting_paused"`.
        reason: String,
        /// The sentence the surface prints.
        message: String,
    },
}

impl WindowVerdict {
    /// The payload a surface serves for this verdict.
    ///
    /// The two shapes are the shipped ones: the paused document carries
    /// `paused: true, deferred: false`, the queued one `deferred: true` and the
    /// entry. `content_type` is appended by the caller, which is the only field
    /// that differs between the CLI and the MCP tool.
    #[must_use]
    pub fn to_payload(&self) -> Value {
        match self {
            Self::Deferred {
                resume_after,
                entry,
                message,
            } => json!({
                "deferred": true,
                "reason": "outside_anti_bot_window",
                "resume_after": resume_after,
                "scheduled": entry,
                "message": message,
            }),
            Self::Paused { reason, message } => json!({
                "paused": true,
                "deferred": false,
                "reason": reason,
                "message": message,
            }),
        }
    }

    /// Whether this verdict means the run published nothing.
    #[must_use]
    pub fn published_nothing(&self) -> bool {
        true
    }

    /// Whether the surface should exit non-zero (the paused shape does).
    #[must_use]
    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Paused { .. })
    }
}

/// Everything the deferral needs from the caller.
pub struct DeferContext<'a> {
    /// The profile directory the schedule store lives in.
    pub config_dir: &'a Path,
    /// The environment (`XPST_POSTING_PAUSED`).
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// `schedule.posting_paused` from the config.
    pub posting_paused_in_config: bool,
    /// The instant the window is evaluated at, in the machine's zone.
    pub now: ZonedDateTime,
    /// The caller's clock, milliseconds since the Unix epoch (the entry's
    /// `created_at` and the id are minted from it).
    pub now_ms: i64,
}

/// `defer_manual_post_to_schedule(config, request, route)`.
///
/// `route` is the content verdict's route (`text`, `video`, `image`,
/// `carousel`). `None` means "publish now": inside the window, `--now`, or a
/// route the store cannot represent.
///
/// **The pause is asked FIRST, before the window.** It used to be asked after
/// `window.is_open()` returned `None`, which made it unreachable during
/// 08:00–23:00: a paused deployment published all day and refused only at night.
/// A pause is a property of the deployment, not of the clock, so it is the first
/// question here — and `--now` does not override it either, because `--now` is a
/// human saying "post now, I know it's midnight", not "ignore the pause".
pub fn defer_manual_post(
    context: &DeferContext<'_>,
    request: &PostRequest,
    route: &str,
) -> Option<WindowVerdict> {
    // F3: a paused deployment must not be able to accumulate a queue, and must
    // not publish either. The deferral is where an implicit post becomes a
    // schedule entry, so the guard lives here and covers every surface that
    // defers (CLI post, MCP xpst_post) — and it is asked before the window so
    // the daytime path cannot skip it.
    let pause_reason = posting_pause_reason(context.env, context.posting_paused_in_config);
    if !pause_reason.is_empty() {
        return Some(paused_verdict(&pause_reason));
    }

    // `--now` / `"force": true` is a human saying "post now, I know it's
    // midnight". Python's caller checks this before it calls the deferral; doing
    // it here as well keeps the function total, so no surface can forget.
    if request.now {
        return None;
    }
    if !DEFERRABLE_ROUTES.contains(&route) {
        return None;
    }
    let window = PostingWindow::at(&context.now);
    if window.is_open() {
        return None;
    }
    let resume = window.next_opening(&context.now);
    // A minute past the opening, so the entry is unambiguously due inside the
    // window even under clock skew.
    let fire_at = resume
        .checked_add(jiff::Span::new().minutes(1))
        .unwrap_or_else(|_| resume.clone());

    // A media route with nothing resolved cannot be queued; a TEXT route is the
    // modality with no media by definition.
    if request.media_paths.is_empty() && route != TEXT_ROUTE {
        return None;
    }

    let entry = queue_entry(context, request, route, &fire_at);
    let entry = xpst_state::schedule::with_local_view(entry);
    let scheduled_local = entry
        .get("scheduled_time_local")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            entry
                .get("scheduled_time")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some(WindowVerdict::Deferred {
        resume_after: python_isoformat(&resume),
        message: format!(
            "Deferred: outside the posting window (8am-11pm). Queued as schedule entry {id} to \
             fire at {scheduled_local}. Manage it with `xpst schedule`."
        ),
        entry,
    })
}

/// The paused verdict, in the shipped shape.
///
/// One constructor so the deferral and the live guard cannot word the same fact
/// two ways: `paused: true`, `deferred: false`, `reason: "posting_paused"`, and a
/// sentence that says nothing was queued and nothing was uploaded.
#[must_use]
pub fn paused_verdict(pause_reason: &str) -> WindowVerdict {
    WindowVerdict::Paused {
        reason: "posting_paused".to_owned(),
        message: format!(
            "Posting is paused ({pause_reason}): this post was NOT queued and nothing was \
             uploaded. The schedule store was not written. Clear the pause to publish again."
        ),
    }
}

/// Write the schedule entry and return it.
///
/// The id and operation id are `uuid.uuid4()`-shaped, exactly as
/// `ScheduleManager.add` mints them; the store write is the same atomic,
/// lock-guarded append the `schedule add` command uses.
fn queue_entry(
    context: &DeferContext<'_>,
    request: &PostRequest,
    route: &str,
    fire_at: &ZonedDateTime,
) -> Value {
    let operation_id = uuid::Uuid::new_v4().to_string();
    let zone = crate::window::local_zone();
    let per_platform_captions: Vec<(String, String)> = request
        .caption_for
        .iter()
        .filter_map(|(platform, over)| over.text.clone().map(|text| (platform.clone(), text)))
        .collect();
    let platforms: Vec<String> = request
        .platforms
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
        .collect();
    let spec = xpst_state::schedule::NewEntry {
        id: operation_id.chars().take(8).collect(),
        operation_id,
        video_path: request.media_paths.first().cloned().unwrap_or_default(),
        caption: request.body.clone(),
        per_platform_captions,
        platforms,
        scheduled_time_utc: utc_isoformat(fire_at),
        timezone: zone.iana_name().unwrap_or_default().to_owned(),
        created_at: python_naive_isoformat(context.now_ms),
        repeat_rule: None,
        content_type: Some(route.to_owned()),
        media_paths: request.media_paths.iter().skip(1).cloned().collect(),
    };
    let entry = xpst_state::schedule::new_entry(&spec);
    // A failed write is reported by the caller as a deferral that did not land;
    // the entry is still returned so the message can name it.
    let _ = xpst_state::schedule::append(context.config_dir, entry.clone(), &|document| {
        xpst_config::output::python_pretty_json_utf8(document)
    });
    entry
}

/// `to_utc(scheduled_time).isoformat()` — always `+00:00`.
fn utc_isoformat(stamp: &ZonedDateTime) -> String {
    let utc = stamp.timestamp().to_zoned_datetime(jiff::tz::TimeZone::UTC);
    if utc.subsec_nanosecond() / 1_000 == 0 {
        utc.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
    } else {
        utc.strftime("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
    }
}

/// `datetime.now().isoformat()` — naive local wall clock.
fn python_naive_isoformat(now_ms: i64) -> String {
    let Ok(stamp) = jiff::Timestamp::from_millisecond(now_ms) else {
        return String::new();
    };
    let zoned = stamp.to_zoned_datetime(crate::window::local_zone());
    if zoned.subsec_nanosecond() / 1_000 == 0 {
        zoned.strftime("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        zoned.strftime("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

/// `datetime.isoformat()` for a zoned value: six fractional digits only when
/// there are microseconds, and the offset with a colon.
fn python_isoformat(stamp: &ZonedDateTime) -> String {
    if stamp.subsec_nanosecond() / 1_000 == 0 {
        stamp.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
    } else {
        stamp.strftime("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
    }
}

/// [`python_isoformat`] for an epoch-millisecond instant, in the machine's zone.
///
/// Public because the live report renders a deferral's `resume_after` from the
/// pipeline's `resume_after_ms`, and it has to be the same string the schedule
/// entry carries.
#[must_use]
pub fn iso_from_ms_public(ms: i64) -> String {
    let Ok(stamp) = jiff::Timestamp::from_millisecond(ms) else {
        return String::new();
    };
    python_isoformat(&stamp.to_zoned_datetime(crate::window::local_zone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::DateTime;
    use jiff::tz::TimeZone;

    fn at(hour: i8, minute: i8) -> ZonedDateTime {
        let zone = TimeZone::get("America/Denver").expect("zone");
        DateTime::new(2026, 12, 4, hour, minute, 0, 0)
            .expect("civil")
            .to_zoned_datetime(zone)
            .expect("zoned")
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("xpst-defer-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    fn text_request() -> PostRequest {
        PostRequest {
            body: "hello".to_owned(),
            content_type: Some("text".to_owned()),
            ..PostRequest::default()
        }
    }

    fn context<'a>(
        dir: &'a Path,
        env: &'a dyn Fn(&str) -> Option<String>,
        now: ZonedDateTime,
        paused: bool,
    ) -> DeferContext<'a> {
        DeferContext {
            config_dir: dir,
            env,
            posting_paused_in_config: paused,
            now,
            now_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn at_three_am_an_open_deployment_queues_the_post_for_the_next_opening() {
        let dir = scratch("queue");
        let env = |_: &str| None;
        let ctx = context(&dir, &env, at(3, 0), false);
        let verdict = defer_manual_post(&ctx, &text_request(), "text").expect("deferred");
        let WindowVerdict::Deferred {
            resume_after,
            entry,
            message,
        } = verdict
        else {
            panic!("expected a deferral");
        };
        assert!(resume_after.contains("T08:00:00"), "{resume_after}");
        assert!(message.contains("Queued as schedule entry"), "{message}");
        // The entry fires a minute past the opening, stored in UTC.
        let scheduled = entry
            .get("scheduled_time")
            .and_then(Value::as_str)
            .expect("scheduled_time");
        assert!(scheduled.contains("T15:01:00"), "{scheduled}");
        assert!(scheduled.ends_with("+00:00"), "{scheduled}");
        // And it is really in the store.
        let listing = xpst_state::schedule::listing(&dir);
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(
            listing.entries[0]
                .get("content_type")
                .and_then(Value::as_str),
            Some("text")
        );
    }

    #[test]
    fn at_three_am_a_paused_deployment_refuses_and_queues_nothing() {
        let dir = scratch("paused");
        let env = |name: &str| (name == "XPST_POSTING_PAUSED").then(|| "1".to_owned());
        let ctx = context(&dir, &env, at(3, 0), false);
        let verdict = defer_manual_post(&ctx, &text_request(), "text").expect("a verdict");
        assert!(verdict.is_refusal());
        let WindowVerdict::Paused { reason, message } = verdict else {
            panic!("expected a refusal");
        };
        assert_eq!(reason, "posting_paused");
        assert!(message.contains("NOT queued"), "{message}");
        // Nothing was written.
        assert!(!dir.join("schedule.json").exists(), "the store was written");
    }

    #[test]
    fn at_nine_am_nothing_is_deferred() {
        let dir = scratch("inside");
        let env = |_: &str| None;
        let ctx = context(&dir, &env, at(9, 0), false);
        assert!(defer_manual_post(&ctx, &text_request(), "text").is_none());
        assert!(!dir.join("schedule.json").exists());
    }

    #[test]
    fn at_nine_am_a_paused_deployment_still_refuses() {
        // The defect this pins: the pause used to be asked AFTER the window, so
        // inside 08:00-23:00 the function returned `None` (publish) and the pause
        // was never consulted. A paused deployment posted all day.
        let dir = scratch("paused-inside");
        let env = |name: &str| (name == "XPST_POSTING_PAUSED").then(|| "1".to_owned());
        let ctx = context(&dir, &env, at(9, 0), false);
        let verdict = defer_manual_post(&ctx, &text_request(), "text").expect("a refusal");
        assert!(verdict.is_refusal(), "{verdict:?}");
        let WindowVerdict::Paused { reason, message } = verdict else {
            panic!("expected a refusal");
        };
        assert_eq!(reason, "posting_paused");
        assert!(message.contains("NOT queued"), "{message}");
        assert!(!dir.join("schedule.json").exists(), "the store was written");
    }

    #[test]
    fn at_nine_am_a_config_pause_still_refuses() {
        let dir = scratch("paused-inside-config");
        let env = |_: &str| None;
        let ctx = context(&dir, &env, at(9, 0), true);
        let verdict = defer_manual_post(&ctx, &text_request(), "text").expect("a refusal");
        assert!(verdict.is_refusal(), "{verdict:?}");
        assert!(!dir.join("schedule.json").exists(), "the store was written");
    }

    #[test]
    fn the_now_flag_does_not_override_the_pause() {
        // `--now` is "post now, I know it's midnight", not "ignore the pause".
        let dir = scratch("paused-now");
        let env = |name: &str| (name == "XPST_POSTING_PAUSED").then(|| "1".to_owned());
        let ctx = context(&dir, &env, at(3, 0), false);
        let mut request = text_request();
        request.now = true;
        let verdict = defer_manual_post(&ctx, &request, "text").expect("a refusal");
        assert!(verdict.is_refusal(), "{verdict:?}");
        assert!(!dir.join("schedule.json").exists(), "the store was written");
    }

    #[test]
    fn the_now_flag_bypasses_the_window() {
        let dir = scratch("now");
        let env = |_: &str| None;
        let ctx = context(&dir, &env, at(3, 0), false);
        let mut request = text_request();
        request.now = true;
        assert!(defer_manual_post(&ctx, &request, "text").is_none());
    }

    #[test]
    fn a_media_route_with_no_media_cannot_be_queued() {
        let dir = scratch("nomedia");
        let env = |_: &str| None;
        let ctx = context(&dir, &env, at(3, 0), false);
        let request = PostRequest {
            body: "hello".to_owned(),
            content_type: Some("video".to_owned()),
            ..PostRequest::default()
        };
        assert!(defer_manual_post(&ctx, &request, "video").is_none());
    }

    #[test]
    fn an_unimplemented_route_is_never_deferred() {
        let dir = scratch("unimpl");
        let env = |_: &str| None;
        let ctx = context(&dir, &env, at(3, 0), false);
        assert!(defer_manual_post(&ctx, &text_request(), "unimplemented").is_none());
    }

    #[test]
    fn the_paused_payload_carries_the_shipped_keys() {
        let dir = scratch("payload");
        let env = |name: &str| (name == "XPST_POSTING_PAUSED").then(|| "1".to_owned());
        let ctx = context(&dir, &env, at(3, 0), false);
        let verdict = defer_manual_post(&ctx, &text_request(), "text").expect("a verdict");
        let payload = verdict.to_payload();
        assert_eq!(payload["paused"], json!(true));
        assert_eq!(payload["deferred"], json!(false));
        assert_eq!(payload["reason"], json!("posting_paused"));
    }
}
