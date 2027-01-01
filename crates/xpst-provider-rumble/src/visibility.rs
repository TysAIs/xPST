//! Upload-time visibility: the `rumble` row of `src/xpst/visibility.py`.
//!
//! The Python registry answers two questions once, for every surface: which
//! provider-native level a requested visibility maps to on a route, and whether
//! that route can honour the request at all. This module is the `rumble` half
//! of that table, and it delegates to the workspace's one port of the registry
//! ([`xpst_core::visibility`]) rather than keeping a second copy of the row.
//!
//! # What the row says
//!
//! Rumble is an **advisory** platform (`_advisory_platform` in
//! `src/xpst/visibility.py`):
//!
//! | field | value |
//! |---|---|
//! | route | `api` |
//! | levels | `public` → `public` |
//! | default | `public` |
//! | policy | `advise` |
//! | note | "it hands the rendition off for a manual upload, so xPST does not publish it at all" |
//!
//! Two consequences follow, and both are the shipped behaviour rather than a
//! choice made here:
//!
//! * A requested `private` or `unlisted` is **not refused** — `refusal` returns
//!   `None` because the policy is `advise`. The plan carries the advisory
//!   sentence ([`advisory`], code `VISIBILITY_UNSUPPORTED`) and the post goes
//!   out at the route's default level, `public`.
//! * `VISIBILITY_UNAVAILABLE` is produced only for a level that is not a
//!   visibility at all (`friends`): `validate` refuses it by name, and the
//!   preflight wraps that sentence in the `VISIBILITY_UNAVAILABLE` blocker.
//!
//! The card that asked for this crate described the rule as "a requested
//! visibility cannot be honoured … the refusal code is `VISIBILITY_UNAVAILABLE`".
//! The shipped registry is advisory, not refusing, for `private`/`unlisted` on
//! Rumble; the fixture captured from the running Python pins that, and this
//! module reproduces it exactly.

use xpst_core::visibility as registry;

/// The refusal code the preflight emits when a requested level cannot be
/// honoured on the route that will run (`xpst.visibility.VISIBILITY_UNAVAILABLE_CODE`).
pub const VISIBILITY_UNAVAILABLE_CODE: &str = registry::VISIBILITY_UNAVAILABLE_CODE;
/// The warning code for a destination that will publish publicly instead
/// (`xpst.visibility.VISIBILITY_UNSUPPORTED_CODE`).
pub const VISIBILITY_UNSUPPORTED_CODE: &str = registry::VISIBILITY_UNSUPPORTED_CODE;
/// The canonical destination state for a refused visibility.
pub const REFUSED_VISIBILITY_STATE: &str = registry::REFUSED_VISIBILITY_STATE;

/// The platform key this module answers for.
pub const PLATFORM: &str = "rumble";
/// The only route Rumble has in the registry.
pub const ROUTE: &str = registry::ROUTE_API;

/// The registry row for Rumble's API route.
///
/// `None` only if the shared registry loses its `rumble` row, which a test
/// pins.
#[must_use]
pub fn support() -> Option<&'static registry::VisibilitySupport> {
    registry::support(PLATFORM, ROUTE)
}

/// The sentence refusing `requested` on Rumble's route, or `None` if honoured.
///
/// `None`/`""` (nothing requested) is never refused. `private`/`unlisted` are
/// not refused either — the row is advisory — but an unknown level is refused
/// by name.
#[must_use]
pub fn refusal(requested: Option<&str>) -> Option<String> {
    registry::refusal(PLATFORM, requested, ROUTE)
}

/// The advisory sentence for a request Rumble cannot honour, or `None`.
///
/// Empty for the default (nothing requested) and for `public`.
#[must_use]
pub fn advisory(requested: Option<&str>) -> Option<String> {
    registry::advisory(PLATFORM, requested, ROUTE)
}

/// The per-destination plan row for a requested visibility, or `None` when
/// nothing was requested.
#[must_use]
pub fn plan_entry(requested: Option<&str>) -> Option<registry::PlanEntry> {
    registry::plan_entry(PLATFORM, requested, ROUTE, None, None)
}

/// The upload receipt row: the level that was actually used, and for whom.
///
/// Always emitted (unlike [`plan_entry`]): after a publish the answer to "what
/// level did this go up at?" must exist even when nobody asked. Mirrors
/// `xpst.visibility.receipt_entry`; `source` is `"request"` when a level was
/// requested and `"creator_info"` otherwise — the Python spelling, kept
/// verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilityReceipt {
    pub requested: Option<String>,
    pub level: Option<String>,
    pub honoured: bool,
    pub route: &'static str,
    pub source: &'static str,
}

/// Build the receipt row for a publish that used `level`.
#[must_use]
pub fn receipt_entry(requested: Option<&str>, level: Option<&str>) -> VisibilityReceipt {
    let value = registry::normalize(requested);
    let row = support();
    let honoured = level.is_some()
        && match &value {
            None => true,
            Some(requested) => row.and_then(|row| row.level_for(Some(requested))) == level,
        };
    VisibilityReceipt {
        source: if value.is_some() {
            "request"
        } else {
            "creator_info"
        },
        requested: value,
        level: level.map(ToString::to_string),
        honoured,
        route: ROUTE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rumble_row_is_advisory_with_public_only() {
        let row = support().expect("the shared registry has a rumble row");
        assert_eq!(row.platform, "rumble");
        assert_eq!(row.route, "api");
        assert_eq!(row.levels, &[("public", "public")]);
        assert_eq!(row.default_level, Some("public"));
        assert_eq!(row.policy, registry::Policy::Advise);
        assert_eq!(
            row.note,
            "it hands the rendition off for a manual upload, so xPST does not publish it at all"
        );
        assert_eq!(row.requestable(), vec!["public"]);
    }

    #[test]
    fn private_and_unlisted_are_advised_not_refused() {
        for level in ["private", "unlisted"] {
            assert_eq!(refusal(Some(level)), None, "{level} is not refused");
            let note = advisory(Some(level)).expect("an advisory sentence");
            assert_eq!(
                note,
                format!(
                    "rumble cannot honour --visibility {level}: it hands the rendition off for a \
                     manual upload, so xPST does not publish it at all. The post is PUBLIC there."
                )
            );
        }
        assert_eq!(refusal(Some("public")), None);
        assert_eq!(advisory(Some("public")), None);
        assert_eq!(refusal(None), None);
        assert_eq!(advisory(None), None);
        assert_eq!(refusal(Some("")), None);
        assert_eq!(advisory(Some("")), None);
    }

    #[test]
    fn an_unknown_level_is_refused_by_name() {
        let sentence = refusal(Some("friends")).expect("an unknown level is refused");
        assert_eq!(
            sentence,
            "'friends' is not a visibility: choose one of public, unlisted, private."
        );
        assert_eq!(VISIBILITY_UNAVAILABLE_CODE, "VISIBILITY_UNAVAILABLE");
        assert_eq!(VISIBILITY_UNSUPPORTED_CODE, "VISIBILITY_UNSUPPORTED");
    }

    #[test]
    fn the_plan_row_states_the_policy_and_the_note() {
        assert_eq!(plan_entry(None), None);
        let public = plan_entry(Some("public")).expect("a plan row");
        assert_eq!(public.requested, "public");
        assert_eq!(public.level.as_deref(), Some("public"));
        assert!(public.honoured);
        assert_eq!(public.enforced, "advise");
        assert!(
            public.note.is_some(),
            "an advise row always carries its note"
        );

        let private = plan_entry(Some("private")).expect("a plan row");
        assert_eq!(private.level, None);
        assert!(!private.honoured);
        assert_eq!(private.enforced, "advise");
        assert!(private.note.is_some());
    }

    #[test]
    fn the_receipt_row_names_the_source_of_the_level() {
        let requested = receipt_entry(Some("private"), Some("public"));
        assert_eq!(requested.source, "request");
        assert!(!requested.honoured);
        assert_eq!(requested.requested.as_deref(), Some("private"));

        let discovered = receipt_entry(None, Some("public"));
        assert_eq!(discovered.source, "creator_info");
        assert!(discovered.honoured);

        let none = receipt_entry(None, None);
        assert_eq!(none.source, "creator_info");
        assert!(!none.honoured);
        assert_eq!(none.level, None);
    }
}
