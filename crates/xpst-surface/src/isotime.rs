//! ISO-8601 stamp parsing and rendering for the schedule surface.
//!
//! `xpst_schedule_add` takes an ISO-8601 `scheduled_time` and the schedule
//! listing renders a stored stamp back in the entry's zone, so both directions
//! live here, on `jiff`:
//!
//! * [`parse`] reads a stamp the way the schedule store writes one —
//!   `YYYY-MM-DDTHH:MM:SS[.fraction]` with an optional numeric offset or `Z`.
//!   A stamp with an offset is an instant; one without is a wall clock, to be
//!   read in the caller's zone. A bare date, an `HH:MM`, a basic-format
//!   `YYYYMMDD` and an ISO week date are all refused: the store never writes
//!   them, and accepting one would silently schedule a post at midnight.
//! * [`render`] writes a zoned value as `YYYY-MM-DDTHH:MM:SS[.ffffff]±HH:MM`,
//!   with the fraction present only when the microsecond field is non-zero.
//!
//! The offset is kept as seconds rather than as a `jiff::tz::Offset` because a
//! caller may write a sub-minute offset (`+05:30:15`); the instant is computed
//! from the wall clock minus the offset, so the sub-minute part is honoured
//! instead of being rounded away.

use jiff::civil::DateTime as CivilDateTime;
use jiff::tz::TimeZone;
use jiff::Timestamp;

/// A parsed stamp: the wall clock plus the offset the caller wrote (`None` =
/// naive, to be read in the caller's zone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub civil: CivilDateTime,
    /// Offset east of UTC, in seconds.
    pub offset: Option<i32>,
}

impl Stamp {
    /// The instant this stamp names, reading a naive one in `zone`.
    ///
    /// A wall clock that a DST transition makes ambiguous resolves to the
    /// earlier instant; one the transition skipped resolves forward. That is
    /// the same choice the schedule store makes when it fires an entry.
    #[must_use]
    pub fn instant(&self, zone: &TimeZone) -> Timestamp {
        match self.offset {
            None => zone
                .to_ambiguous_zoned_datetime(self.civil)
                .compatible()
                .map(|zoned| zoned.timestamp())
                .unwrap_or_else(|_| self.civil_utc()),
            Some(seconds) => {
                let base = self.civil_utc();
                let nanos = base.as_nanosecond() - i128::from(seconds) * 1_000_000_000;
                Timestamp::from_nanosecond(nanos).unwrap_or(Timestamp::UNIX_EPOCH)
            }
        }
    }

    /// The wall clock read as if it were UTC — the base every offset is applied
    /// to.
    fn civil_utc(&self) -> Timestamp {
        self.civil
            .to_zoned_datetime(TimeZone::UTC)
            .map(|zoned| zoned.timestamp())
            .unwrap_or(Timestamp::UNIX_EPOCH)
    }
}

/// Parse `YYYY-MM-DDTHH:MM:SS[.fraction][offset]`.
///
/// The separator between the date and the time may be `T`, `t` or a space; the
/// offset may be `Z`, `z`, `±HH:MM`, `±HHMM`, `±HH:MM:SS` or `±HHMMSS`. A
/// fraction is truncated to nine digits (nanoseconds) rather than refused.
pub fn parse(raw: &str) -> Option<Stamp> {
    let (date, rest) = split_date(raw)?;
    let (civil, offset) = match rest {
        None => (date.at(0, 0, 0, 0), None),
        Some(time) => split_time(date, time)?,
    };
    Some(Stamp { civil, offset })
}

/// Split the date off the front, returning it and the time part (if any).
fn split_date(raw: &str) -> Option<(jiff::civil::Date, Option<&str>)> {
    let bytes = raw.as_bytes();
    // A bare date is refused: the store always writes a time part, and
    // accepting `2026-12-01` would silently schedule a post at midnight.
    if bytes.len() < 11 {
        return None;
    }
    let year = number(bytes, 0, 4)? as i16;
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let month = number(bytes, 5, 2)? as i8;
    let day = number(bytes, 8, 2)? as i8;
    let date = jiff::civil::Date::new(year, month, day).ok()?;
    let rest = &raw[10..];
    if rest.is_empty() {
        return Some((date, None));
    }
    // The date/time separator is one character: `T`, `t` or a space.
    let mut chars = rest.chars();
    let separator = chars.next()?;
    if !matches!(separator, 'T' | 't' | ' ') {
        return None;
    }
    Some((date, Some(chars.as_str())))
}

/// Split the time part into a civil datetime and an offset.
fn split_time(date: jiff::civil::Date, time: &str) -> Option<(CivilDateTime, Option<i32>)> {
    let bytes = time.as_bytes();
    if bytes.len() < 8 {
        return None;
    }
    let hour = number(bytes, 0, 2)? as i8;
    if bytes[2] != b':' {
        return None;
    }
    let minute = number(bytes, 3, 2)? as i8;
    if bytes[5] != b':' {
        return None;
    }
    let second = number(bytes, 6, 2)? as i8;
    let mut rest = &time[8..];

    let mut nanos = 0i32;
    if let Some(after) = rest.strip_prefix('.') {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let mut value = 0i32;
        for (index, byte) in after.as_bytes()[..digits.min(9)].iter().enumerate() {
            value += i32::from(byte - b'0') * 10i32.pow(8 - index as u32);
        }
        nanos = value;
        rest = &after[digits..];
    }

    // `Date::at` panics on an out-of-range field, so the range is checked here
    // and a bad value is a parse failure rather than a crash.
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return None;
    }
    let civil = date.at(hour, minute, second, nanos);
    Some((civil, parse_offset(rest)?))
}

/// `Z`, `z`, `±HH:MM[:SS]` or `±HHMM[SS]`, and nothing else.
fn parse_offset(text: &str) -> Option<Option<i32>> {
    if text.is_empty() {
        return Some(None);
    }
    if text == "Z" || text == "z" {
        return Some(Some(0));
    }
    let bytes = text.as_bytes();
    let sign = match bytes[0] {
        b'+' => 1i32,
        b'-' => -1i32,
        _ => return None,
    };
    let body = &text[1..];
    let body_bytes = body.as_bytes();
    let (hours, minutes, seconds) = if body_bytes.len() >= 3 && body_bytes[2] == b':' {
        let hours = number(body_bytes, 0, 2)? as i32;
        let minutes = number(body_bytes, 3, 2)? as i32;
        let seconds = if body_bytes.len() == 5 {
            0
        } else if body_bytes.len() == 8 && body_bytes[5] == b':' {
            number(body_bytes, 6, 2)? as i32
        } else {
            return None;
        };
        (hours, minutes, seconds)
    } else if body_bytes.len() == 4 {
        (
            number(body_bytes, 0, 2)? as i32,
            number(body_bytes, 2, 2)? as i32,
            0,
        )
    } else if body_bytes.len() == 6 {
        (
            number(body_bytes, 0, 2)? as i32,
            number(body_bytes, 2, 2)? as i32,
            number(body_bytes, 4, 2)? as i32,
        )
    } else {
        return None;
    };
    if minutes > 59 || seconds > 59 {
        return None;
    }
    Some(Some(sign * (hours * 3600 + minutes * 60 + seconds)))
}

/// `n` ASCII digits at `start`, as an integer.
fn number(text: &[u8], start: usize, width: usize) -> Option<u64> {
    let slice = text.get(start..start + width)?;
    let mut value = 0u64;
    for byte in slice {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u64::from(byte - b'0');
    }
    Some(value)
}

/// Render a zoned value as `YYYY-MM-DDTHH:MM:SS[.ffffff]±HH:MM`.
///
/// The fraction is six digits when the microsecond field is non-zero and absent
/// when it is zero, which is the shape the schedule store writes.
#[must_use]
pub fn render(value: &jiff::ZonedDateTime) -> String {
    if value.subsec_nanosecond() / 1_000 == 0 {
        value.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
    } else {
        value.strftime("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
    }
}

/// Render a naive wall clock as `YYYY-MM-DDTHH:MM:SS[.ffffff]`.
#[must_use]
pub fn render_naive(value: CivilDateTime) -> String {
    if value.subsec_nanosecond() / 1_000 == 0 {
        value.strftime("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        value.strftime("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &str) -> Stamp {
        parse(raw).unwrap_or_else(|| panic!("{raw} parses"))
    }

    #[test]
    fn a_naive_stamp_is_a_wall_clock() {
        let stamp = parsed("2026-12-01T09:30:00");
        assert_eq!(stamp.civil.to_string(), "2026-12-01T09:30:00");
        assert_eq!(stamp.offset, None);
    }

    #[test]
    fn an_offset_makes_it_an_instant() {
        let stamp = parsed("2026-12-01T09:30:00+00:00");
        assert_eq!(stamp.offset, Some(0));
        assert_eq!(
            stamp.instant(&TimeZone::UTC).to_string(),
            "2026-12-01T09:30:00Z"
        );
        let stamp = parsed("2026-12-01T09:30:00-05:00");
        assert_eq!(stamp.offset, Some(-5 * 3600));
        assert_eq!(
            stamp.instant(&TimeZone::UTC).to_string(),
            "2026-12-01T14:30:00Z"
        );
    }

    #[test]
    fn z_and_basic_offsets_are_accepted() {
        assert_eq!(parsed("2026-12-01T09:30:00Z").offset, Some(0));
        assert_eq!(parsed("2026-12-01T09:30:00+0530").offset, Some(19_800));
        assert_eq!(parsed("2026-12-01T09:30:00+05:30").offset, Some(19_800));
    }

    #[test]
    fn a_sub_minute_offset_is_honoured() {
        let stamp = parsed("2026-12-01T09:30:00+05:30:15");
        assert_eq!(stamp.offset, Some(19_815));
        assert_eq!(
            stamp.instant(&TimeZone::UTC).to_string(),
            "2026-12-01T03:59:45Z"
        );
    }

    #[test]
    fn a_fraction_is_truncated_to_nanoseconds() {
        let stamp = parsed("2026-12-01T09:30:00.123456789123+00:00");
        assert_eq!(stamp.civil.subsec_nanosecond(), 123_456_789);
    }

    #[test]
    fn a_space_separator_is_accepted() {
        assert_eq!(
            parsed("2026-12-01 09:30:00").civil.to_string(),
            "2026-12-01T09:30:00"
        );
    }

    #[test]
    fn shapes_the_store_never_writes_are_refused() {
        for raw in [
            "2026-12-01",
            "2026-12-01T09:30",
            "20261201",
            "2026-W01",
            "2026-12-01X09:30:00",
            "not-a-time",
            "",
            "2026-12-01T09:30:00+05",
            "2026-12-01T09:30:00+05:30:15:00",
            "2026-12-01T09:30:00.",
        ] {
            assert!(parse(raw).is_none(), "{raw} must be refused");
        }
    }

    #[test]
    fn out_of_range_fields_are_refused() {
        for raw in [
            "2026-13-01T09:30:00",
            "2026-02-30T09:30:00",
            "2026-12-01T24:00:00",
            "2026-12-01T09:60:00",
            "2026-12-01T09:30:60",
            "2026-12-01T09:30:00+05:60",
        ] {
            assert!(parse(raw).is_none(), "{raw} must be refused");
        }
    }

    #[test]
    fn a_naive_stamp_is_read_in_the_callers_zone() {
        let zone = TimeZone::get("America/New_York").expect("zone");
        let stamp = parsed("2026-12-01T09:30:00");
        assert_eq!(
            stamp.instant(&zone).to_string(),
            "2026-12-01T14:30:00Z",
            "09:30 in New York is 14:30 UTC in December"
        );
    }

    #[test]
    fn render_omits_a_zero_fraction_and_keeps_six_digits_otherwise() {
        let stamp = parsed("2026-12-01T09:30:00+00:00");
        let zoned = stamp
            .instant(&TimeZone::UTC)
            .to_zoned_datetime(TimeZone::UTC);
        assert_eq!(render(&zoned), "2026-12-01T09:30:00+00:00");

        let stamp = parsed("2026-12-01T09:30:00.5+00:00");
        let zoned = stamp
            .instant(&TimeZone::UTC)
            .to_zoned_datetime(TimeZone::UTC);
        assert_eq!(render(&zoned), "2026-12-01T09:30:00.500000+00:00");
    }

    #[test]
    fn a_round_trip_through_render_and_parse_is_stable() {
        for raw in [
            "2026-12-01T09:30:00+00:00",
            "2026-11-20T04:00:00-05:00",
            "2026-11-20T14:30:00+05:30",
            "2026-11-20T09:00:00.500000+00:00",
        ] {
            let stamp = parsed(raw);
            let zoned = stamp
                .instant(&TimeZone::UTC)
                .to_zoned_datetime(TimeZone::UTC);
            let rendered = render(&zoned);
            let again = parsed(&rendered);
            assert_eq!(again.instant(&TimeZone::UTC), stamp.instant(&TimeZone::UTC));
        }
    }
}
