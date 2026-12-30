//! Upload-time visibility: the `tiktok` rows of `src/xpst/visibility.py`.
//!
//! The Python registry answers two questions once, for every surface: which
//! provider-native level a requested visibility maps to on a route, and whether
//! that route can honour the request at all. This module is the `tiktok` half
//! of that table, ported verbatim — the level map, the notes, the refusal
//! sentence and the plan/receipt row shapes — so the Rust engine and the
//! Python engine cannot disagree about what "private" means on TikTok.
//!
//! Two policies, deliberately different:
//!
//! * `REFUSE` — the route cannot honour the request, and publishing anyway
//!   would silently produce something the caller did not ask for. The request
//!   is refused with [`TIKTOK_VISIBILITY_REFUSED`] and nothing is sent.
//! * `ADVISE` — no route to the destination could honour it (X has no private
//!   mode). Not used by any TikTok row; kept so the vocabulary matches the
//!   registry.
//!
//! The four TikTok routes:
//!
//! | route | levels | default |
//! |---|---|---|
//! | `api` (Direct Post) | `public` → `PUBLIC_TO_EVERYONE`, `private` → `SELF_ONLY` | none (creator_info decides) |
//! | `tiktok_browser` | `public` → `public` | `public` |
//! | `inbox_draft` | none | none |
//! | `tiktok_aggregator` | `public` → `PUBLIC_TO_EVERYONE` | `PUBLIC_TO_EVERYONE` |
//!
//! This crate implements the `api` and `inbox_draft` routes. The browser route
//! is deliberately absent (no browser automation in core), and the aggregator
//! route is a rented vendor app, not this crate's protocol; both rows are
//! ported so a caller can ask the registry about them and get the Python
//! answer.

use std::fmt;

/// What a caller may ask for. The CLI rejects anything else at its parser
/// (exit 2) and the uploaders refuse it by name, so an unknown value can never
/// be coerced into "public".
pub const PUBLIC: &str = "public";
pub const UNLISTED: &str = "unlisted";
pub const PRIVATE: &str = "private";
/// The canonical order of the request vocabulary.
pub const VISIBILITY_CHOICES: [&str; 3] = [PUBLIC, UNLISTED, PRIVATE];

/// The refusal code the Python uploader prefixes its visibility refusals with.
pub const TIKTOK_VISIBILITY_REFUSED: &str = "TIKTOK_VISIBILITY_REFUSED";

/// The canonical destination state for a destination that refused the requested
/// level (`xpst.visibility.REFUSED_VISIBILITY_STATE`).
pub const REFUSED_VISIBILITY_STATE: &str = "refused_visibility";

/// The policy a route applies to a request it cannot honour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Refuse the request; publish nothing.
    Refuse,
    /// Publish publicly and say so.
    Advise,
}

impl Policy {
    /// The stable machine spelling (`refuse` / `advise`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Refuse => "refuse",
            Self::Advise => "advise",
        }
    }
}

/// A TikTok publishing route the registry keys on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The documented Direct Post endpoint (`post/publish/video/init`).
    Api,
    /// TikTok Studio's web composer (unofficial; not implemented in this crate).
    TiktokBrowser,
    /// The inbox-draft upload (`post/publish/video/upload`).
    InboxDraft,
    /// A rented aggregator (Zernio) that owns the audited TikTok app.
    TiktokAggregator,
}

impl Route {
    /// The stable machine spelling (`api`, `tiktok_browser`, `inbox_draft`,
    /// `tiktok_aggregator`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::TiktokBrowser => "tiktok_browser",
            Self::InboxDraft => "inbox_draft",
            Self::TiktokAggregator => "tiktok_aggregator",
        }
    }
}

impl fmt::Display for Route {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// What ONE destination route can do about an upload-time visibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibilitySupport {
    /// Destination name, lower-case (`tiktok`).
    pub platform: &'static str,
    /// The publish route this row describes.
    pub route: Route,
    /// `(requested level, provider-native level)` pairs — only the levels this
    /// route really honours. A request missing from this map cannot be honoured
    /// on this route.
    pub levels: &'static [(&'static str, &'static str)],
    /// The native level this route uses when nothing was requested (`None` when
    /// the route has no such control).
    pub default_level: Option<&'static str>,
    pub policy: Policy,
    /// The sentence every surface quotes as the reason.
    pub note: &'static str,
}

impl VisibilitySupport {
    /// The provider-native level for `requested`, or `None` if unsupported.
    #[must_use]
    pub fn level_for(&self, requested: Option<&str>) -> Option<&'static str> {
        let value = normalize(requested)?;
        self.levels
            .iter()
            .find(|(level, _)| *level == value)
            .map(|(_, native)| *native)
    }

    /// The visibility levels this route honours, in canonical order.
    #[must_use]
    pub fn requestable(&self) -> Vec<&'static str> {
        VISIBILITY_CHOICES
            .iter()
            .copied()
            .filter(|level| self.levels.iter().any(|(name, _)| name == level))
            .collect()
    }
}

const TIKTOK_API: VisibilitySupport = VisibilitySupport {
    platform: "tiktok",
    route: Route::Api,
    levels: &[(PUBLIC, "PUBLIC_TO_EVERYONE"), (PRIVATE, "SELF_ONLY")],
    default_level: None,
    policy: Policy::Refuse,
    note: "TikTok Direct Post writes post_info.privacy_level: private is SELF_ONLY and public is \
           PUBLIC_TO_EVERYONE. TikTok has no unlisted level, and the level is validated against \
           creator_info/query — a level the client may not use is refused, never downgraded.",
};

const TIKTOK_BROWSER: VisibilitySupport = VisibilitySupport {
    platform: "tiktok",
    route: Route::TiktokBrowser,
    levels: &[(PUBLIC, "public")],
    default_level: Some("public"),
    policy: Policy::Refuse,
    note: "TikTok's browser-native route drives TikTok Studio's composer, which decides the \
           audience itself: xPST can neither read nor set it, and that route publishes publicly.",
};

const TIKTOK_DRAFT: VisibilitySupport = VisibilitySupport {
    platform: "tiktok",
    route: Route::InboxDraft,
    levels: &[],
    default_level: None,
    policy: Policy::Refuse,
    note: "An inbox draft is finished by hand in the TikTok app, so xPST never publishes it and \
           cannot honour a visibility for it.",
};

const TIKTOK_AGGREGATOR: VisibilitySupport = VisibilitySupport {
    platform: "tiktok",
    route: Route::TiktokAggregator,
    // Business-app connections publish video publicly only. There is
    // deliberately no private/unlisted level here: a "post it privately"
    // request must be REFUSED, not silently turned into a public post.
    levels: &[(PUBLIC, "PUBLIC_TO_EVERYONE")],
    default_level: Some("PUBLIC_TO_EVERYONE"),
    policy: Policy::Refuse,
    note: "The rented aggregator route posts through a TikTok for Business connection, which \
           publishes video publicly only (PUBLIC_TO_EVERYONE); there is no private or unlisted \
           level on it.",
};

/// The registry row for one TikTok route.
#[must_use]
pub const fn support(route: Route) -> &'static VisibilitySupport {
    match route {
        Route::Api => &TIKTOK_API,
        Route::TiktokBrowser => &TIKTOK_BROWSER,
        Route::InboxDraft => &TIKTOK_DRAFT,
        Route::TiktokAggregator => &TIKTOK_AGGREGATOR,
    }
}

/// Canonical spelling of a request: lower-case, empty → `None`.
///
/// `None`/`""` mean "nothing was requested" and are NOT the same as `"public"`:
/// an unrequested post keeps the destination's own default (and, on TikTok,
/// today's reactive downgrade for an unaudited client).
#[must_use]
pub fn normalize(requested: Option<&str>) -> Option<String> {
    let raw = requested.unwrap_or_default().trim().to_ascii_lowercase();
    if raw.is_empty() {
        None
    } else {
        Some(raw)
    }
}

/// The refusal sentence for an unknown level, or `None` when it is valid.
///
/// Mirrors `xpst.visibility.validate`: `{requested!r} is not a visibility:
/// choose one of public, unlisted, private.` — Python's `repr` of a string is
/// single-quoted, so the sentence quotes the raw request that way.
#[must_use]
pub fn validate(requested: Option<&str>) -> Option<String> {
    let value = normalize(requested)?;
    if VISIBILITY_CHOICES.contains(&value.as_str()) {
        return None;
    }
    let raw = requested.unwrap_or_default();
    Some(format!(
        "'{raw}' is not a visibility: choose one of {}.",
        VISIBILITY_CHOICES.join(", ")
    ))
}

/// The sentence refusing `requested` on this route, or `None` if honoured.
///
/// `None`/`""` (nothing requested) is never refused. A level the route does not
/// honour is refused with the registry's own note, so the CLI, the plan, the
/// MCP tool and the uploader all quote one reason.
#[must_use]
pub fn refusal(requested: Option<&str>, route: Route) -> Option<String> {
    let value = normalize(requested)?;
    if let Some(invalid) = validate(Some(&value)) {
        return Some(invalid);
    }
    let row = support(route);
    if row.levels.iter().any(|(level, _)| *level == value) {
        return None;
    }
    if row.policy != Policy::Refuse {
        return None;
    }
    Some(format!(
        "{} cannot honour --visibility {value} on this route: {} The request is refused rather \
         than posting publicly; drop --visibility {value} (the post is public there) or use a \
         route that can honour it.",
        row.platform, row.note
    ))
}

/// The per-destination plan row for a *requested* visibility.
///
/// `None` when nothing was requested, so the default payload shape is
/// untouched. Otherwise it states the level that would be used and whether the
/// route can honour it at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilityPlan {
    pub requested: String,
    pub level: Option<String>,
    pub honoured: bool,
    pub route: Route,
    pub enforced: Policy,
    pub note: Option<&'static str>,
}

/// Build the plan row for a requested visibility.
///
/// `level` overrides the registry's static answer for a refusal that only the
/// provider could settle (the client may not use the level according to
/// `creator_info/query`); `honoured` overrides the static answer the same way.
#[must_use]
pub fn plan_entry(
    requested: Option<&str>,
    route: Route,
    level: Option<&'static str>,
    honoured: Option<bool>,
) -> Option<VisibilityPlan> {
    let value = normalize(requested)?;
    let row = support(route);
    let native = level
        .map(ToString::to_string)
        .or_else(|| row.level_for(Some(&value)).map(ToString::to_string));
    let can_honour = honoured.unwrap_or(native.is_some());
    let note = if !can_honour || row.policy == Policy::Advise {
        Some(row.note)
    } else {
        None
    };
    Some(VisibilityPlan {
        requested: value,
        level: native,
        honoured: can_honour,
        route,
        enforced: row.policy,
        note,
    })
}

/// The upload receipt row: the level that was actually used, and for whom.
///
/// Always emitted (unlike [`plan_entry`]): after a publish the answer to "what
/// level did this go up at?" must exist even when nobody asked, which is
/// precisely the case TikTok's creator_info discovery decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilityReceipt {
    pub requested: Option<String>,
    pub level: Option<String>,
    pub honoured: bool,
    pub route: Route,
    /// `"request"` when a level was requested, `"creator_info"` otherwise —
    /// the Python `receipt_entry` spelling, kept verbatim.
    pub source: &'static str,
}

/// Build the receipt row for a publish that used `level` on `route`.
#[must_use]
pub fn receipt_entry(
    requested: Option<&str>,
    level: Option<&str>,
    route: Route,
) -> VisibilityReceipt {
    let value = normalize(requested);
    let row = support(route);
    let honoured = level.is_some()
        && match &value {
            None => true,
            Some(requested) => level == row.level_for(Some(requested)),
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
        route,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_registry_states_each_route_honestly() {
        let api = support(Route::Api);
        assert_eq!(api.level_for(Some("private")), Some("SELF_ONLY"));
        assert_eq!(api.level_for(Some("public")), Some("PUBLIC_TO_EVERYONE"));
        assert_eq!(api.level_for(Some("unlisted")), None);
        assert_eq!(api.default_level, None);
        assert_eq!(api.requestable(), vec!["public", "private"]);

        let browser = support(Route::TiktokBrowser);
        assert_eq!(browser.level_for(Some("private")), None);
        assert!(refusal(Some("private"), Route::TiktokBrowser).is_some());

        let draft = support(Route::InboxDraft);
        assert!(draft.levels.is_empty());
        assert!(refusal(Some("private"), Route::InboxDraft).is_some());

        let aggregator = support(Route::TiktokAggregator);
        assert_eq!(aggregator.level_for(Some("private")), None);
        assert_eq!(
            aggregator.level_for(Some("public")),
            Some("PUBLIC_TO_EVERYONE")
        );
    }

    #[test]
    fn nothing_requested_is_never_refused() {
        assert_eq!(refusal(None, Route::Api), None);
        assert_eq!(refusal(Some(""), Route::Api), None);
        assert_eq!(refusal(Some("   "), Route::Api), None);
        assert_eq!(plan_entry(None, Route::Api, None, None), None);
    }

    #[test]
    fn an_unknown_level_is_refused_by_name() {
        let sentence = refusal(Some("friends"), Route::Api).expect("unknown level is refused");
        assert_eq!(
            sentence,
            "'friends' is not a visibility: choose one of public, unlisted, private."
        );
        assert_eq!(validate(Some("friends")), Some(sentence));
        assert_eq!(validate(Some("PUBLIC")), None);
    }

    #[test]
    fn unlisted_is_refused_on_the_api_route_with_the_registry_note() {
        let sentence = refusal(Some("unlisted"), Route::Api).expect("unlisted is refused");
        assert!(sentence.starts_with("tiktok cannot honour --visibility unlisted on this route: "));
        assert!(sentence.contains("TikTok has no unlisted level"));
        assert!(sentence.contains("drop --visibility unlisted"));
    }

    #[test]
    fn the_plan_row_states_the_level_and_whether_it_is_honoured() {
        let plan = plan_entry(Some("private"), Route::Api, None, None).expect("a plan row");
        assert_eq!(plan.requested, "private");
        assert_eq!(plan.level.as_deref(), Some("SELF_ONLY"));
        assert!(plan.honoured);
        assert_eq!(plan.enforced, Policy::Refuse);
        assert_eq!(plan.note, None);

        let refused = plan_entry(Some("unlisted"), Route::Api, None, None).expect("a plan row");
        assert_eq!(refused.level, None);
        assert!(!refused.honoured);
        assert!(refused.note.is_some());

        let not_offered =
            plan_entry(Some("private"), Route::Api, Some("SELF_ONLY"), Some(false)).expect("row");
        assert_eq!(not_offered.level.as_deref(), Some("SELF_ONLY"));
        assert!(!not_offered.honoured);
        assert!(not_offered.note.is_some());
    }

    #[test]
    fn the_receipt_row_names_the_source_of_the_level() {
        let requested = receipt_entry(Some("private"), Some("SELF_ONLY"), Route::Api);
        assert_eq!(requested.source, "request");
        assert!(requested.honoured);

        let discovered = receipt_entry(None, Some("PUBLIC_TO_EVERYONE"), Route::Api);
        assert_eq!(discovered.source, "creator_info");
        assert!(discovered.honoured);

        let draft = receipt_entry(None, None, Route::InboxDraft);
        assert_eq!(draft.source, "creator_info");
        assert!(!draft.honoured);
        assert_eq!(draft.level, None);
    }
}
