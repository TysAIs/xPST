//! The publish request: one envelope, a typed destination target, and the
//! per-target validation that runs before anything is written or sent.
//!
//! This is the first half of the unified publish job model
//! (`docs/PUBLISHING-PLATFORM-PLAN.md` §4). The shape is xPST's own; the idea —
//! one request with the destination as a field rather than one endpoint per
//! platform — is the part worth having, because it is what lets an agent say
//! "publish this to these three places" once and get one answer.
//!
//! Three rules are contract, not implementation detail:
//!
//! * **Refuse, never truncate or default.** An unknown destination, a content
//!   type the destination cannot publish, an over-limit caption, a visibility
//!   the route cannot honour, and a local file offered to a destination that
//!   fetches its own media are all refusals carrying the number or the reason
//!   that caused them. Nothing is silently shortened, downgraded or dropped.
//! * **Validation is pure.** No file is opened, no socket is opened, no clock is
//!   read. The caller supplies the destination capabilities and the TikTok route
//!   inputs; the same request validates the same way on a phone, in an agent and
//!   in the CLI.
//! * **A request that validates to nothing is refused as a whole.** A job that
//!   can publish nowhere is a job an agent will poll forever, so it is never
//!   created.
//!
//! What this module does NOT do: measure media (that is `xpst-core`'s route
//! planner, which needs a probe), publish anything, or decide *when*. It answers
//! "may this request be attempted at these destinations, and if not why not".

use std::fmt;

use serde::{Deserialize, Serialize};

use xpst_core::content::{self, ContentType, MediaTransport};
use xpst_core::ingest::DestinationCapability;
use xpst_core::visibility::{self, TiktokRoute};

/// Stable refusal codes. A client branches on these; the human sentence lives in
/// [`Refusal::message`].
///
/// The ids are the product's own vocabulary and are pinned by tests, so a
/// rename is a wire change.
pub mod code {
    /// The destination is not one xPST publishes to.
    pub const UNKNOWN_DESTINATION: &str = "UNKNOWN_DESTINATION";
    /// The destination is declared but this engine has no publish path for it.
    pub const DESTINATION_NOT_IMPLEMENTED: &str = "DESTINATION_NOT_IMPLEMENTED";
    /// The destination is turned off in the operator's configuration.
    pub const PLATFORM_DISABLED: &str = "PLATFORM_DISABLED";
    /// The destination cannot publish this content type.
    pub const CONTENT_TYPE_UNSUPPORTED: &str = "content_type.unsupported";
    /// The caption is longer than the destination's verified limit.
    pub const CAPTION_TOO_LONG: &str = "CAPTION_TOO_LONG";
    /// The requested visibility cannot be honoured on the route that will run.
    pub const VISIBILITY_UNAVAILABLE: &str = "VISIBILITY_UNAVAILABLE";
    /// A local file was offered to a destination that fetches its own media.
    pub const MEDIA_TRANSPORT: &str = "content_type.media_transport";
    /// The request carries no media for a content type that needs some.
    pub const MEDIA_REQUIRED: &str = "MEDIA_REQUIRED";
    /// The request carries media for a content type that takes none.
    pub const MEDIA_UNEXPECTED: &str = "MEDIA_UNEXPECTED";
    /// More media items than one post may carry.
    pub const TOO_MANY_MEDIA: &str = "TOO_MANY_MEDIA";
    /// The target list is empty, or every target was refused.
    pub const NO_TARGETS: &str = "NO_TARGETS";
    /// The same destination appears twice in one request.
    pub const DUPLICATE_TARGET: &str = "DUPLICATE_TARGET";
    /// The caption is empty.
    pub const CAPTION_REQUIRED: &str = "CAPTION_REQUIRED";
}

/// One refusal: a stable code, the destination it is about (empty when the
/// refusal is about the request as a whole), and a sentence a human can act on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub code: String,
    pub destination: String,
    pub message: String,
}

impl Refusal {
    #[must_use]
    pub fn new(
        code: impl Into<String>,
        destination: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            destination: destination.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.destination.is_empty() {
            write!(f, "{}: {}", self.code, self.message)
        } else {
            write!(f, "{} ({}): {}", self.code, self.destination, self.message)
        }
    }
}

/// Where the media comes from.
///
/// A local path is the shipped default. A public URL is the transport a
/// destination that fetches its own media needs (Threads today); it is a
/// distinct variant rather than a string with a scheme test so a caller cannot
/// hand a local path to a URL destination by accident.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSource {
    /// A file on the operator's machine.
    Local { path: String },
    /// A public URL the destination fetches itself.
    PublicUrl { url: String },
}

impl MediaSource {
    #[must_use]
    pub fn local(path: impl Into<String>) -> Self {
        Self::Local { path: path.into() }
    }

    #[must_use]
    pub fn public_url(url: impl Into<String>) -> Self {
        Self::PublicUrl { url: url.into() }
    }

    /// The path or URL, whichever this source carries.
    #[must_use]
    pub fn location(&self) -> &str {
        match self {
            Self::Local { path } => path,
            Self::PublicUrl { url } => url,
        }
    }

    /// The transport this source needs.
    #[must_use]
    pub fn transport(&self) -> MediaTransport {
        match self {
            Self::Local { .. } => MediaTransport::LocalUpload,
            Self::PublicUrl { .. } => MediaTransport::PublicUrl,
        }
    }
}

/// The content a request carries.
///
/// `content_type` is explicit rather than inferred: inference needs a media
/// probe, and a request that has not been measured yet must still be able to say
/// what it is. A caller that does not know passes [`ContentType::Video`] for a
/// single video file, which is what the shipped CLI does for `--video`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    /// The canonical content type, on the wire as its canonical spelling.
    #[serde(with = "content_type_wire")]
    pub content_type: ContentType,
    /// Ordered media. Empty for a text post; one item for a single post; two or
    /// more for a carousel.
    #[serde(default)]
    pub media: Vec<MediaSource>,
    /// The post text. Empty is allowed only for media-only posts.
    #[serde(default)]
    pub caption: String,
}

/// `ContentType` on the wire as its canonical string.
///
/// `xpst-core` is deliberately dependency-light (no `serde` derive), and the
/// canonical spelling is already the product's vocabulary, so the wire form is
/// the string rather than a derived enum tag. An unknown spelling is a
/// deserialization error, never a default.
mod content_type_wire {
    use serde::{Deserialize, Deserializer, Serializer};

    use xpst_core::content::{coerce_content_type, ContentType};

    pub fn serialize<S: Serializer>(value: &ContentType, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ContentType, D::Error> {
        let raw = String::deserialize(deserializer)?;
        coerce_content_type(&raw).map_err(serde::de::Error::custom)
    }
}

impl Content {
    /// A text post: caption only, no media.
    #[must_use]
    pub fn text(caption: impl Into<String>) -> Self {
        Self {
            content_type: ContentType::Text,
            media: Vec::new(),
            caption: caption.into(),
        }
    }

    /// One local media file with a caption.
    #[must_use]
    pub fn media(
        content_type: ContentType,
        path: impl Into<String>,
        caption: impl Into<String>,
    ) -> Self {
        Self {
            content_type,
            media: vec![MediaSource::local(path)],
            caption: caption.into(),
        }
    }

    /// A carousel of local files.
    #[must_use]
    pub fn carousel(paths: Vec<String>, caption: impl Into<String>) -> Self {
        Self {
            content_type: ContentType::Carousel,
            media: paths.into_iter().map(MediaSource::local).collect(),
            caption: caption.into(),
        }
    }
}

/// One destination in a request, with its own optional overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishTarget {
    /// The destination id (`youtube`, `x`, …). Validated against the capability
    /// table, never defaulted.
    pub destination: String,
    /// Per-destination caption override. `None` means "use the request caption".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// Requested upload-time visibility (`public` / `unlisted` / `private`).
    /// `None` means nothing was requested, which is NOT the same as `public`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
}

impl PublishTarget {
    #[must_use]
    pub fn new(destination: impl Into<String>) -> Self {
        Self {
            destination: destination.into(),
            caption: None,
            visibility: None,
        }
    }

    #[must_use]
    pub fn with_caption(mut self, caption: impl Into<String>) -> Self {
        self.caption = Some(caption.into());
        self
    }

    #[must_use]
    pub fn with_visibility(mut self, visibility: impl Into<String>) -> Self {
        self.visibility = Some(visibility.into());
        self
    }

    /// The caption this target publishes: its own override, else the request's.
    #[must_use]
    pub fn effective_caption<'a>(&'a self, request_caption: &'a str) -> &'a str {
        self.caption.as_deref().unwrap_or(request_caption)
    }
}

/// When the job should publish.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Schedule {
    /// Publish as soon as the scheduler can (subject to caps and cooldowns).
    #[default]
    Now,
    /// Publish no earlier than this instant (milliseconds since the Unix epoch).
    At { at_ms: i64 },
    /// Let the scheduler pick the next instant the caps allow.
    NextFreeSlot,
}

/// The one request type. Everything a caller wants to publish is one of these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishRequest {
    pub content: Content,
    pub targets: Vec<PublishTarget>,
    #[serde(default)]
    pub schedule: Schedule,
}

impl PublishRequest {
    #[must_use]
    pub fn new(content: Content, targets: Vec<PublishTarget>) -> Self {
        Self {
            content,
            targets,
            schedule: Schedule::Now,
        }
    }

    #[must_use]
    pub fn with_schedule(mut self, schedule: Schedule) -> Self {
        self.schedule = schedule;
        self
    }
}

/// The machine-dependent inputs validation needs, supplied by the caller.
///
/// `capabilities` is the same per-destination row the route planner takes, so a
/// job and a preflight cannot disagree about whether a destination is enabled or
/// what it can publish. `tiktok` is the route configuration the visibility
/// registry reads; `None` means "no TikTok account configured", which resolves
/// to the official API route.
#[derive(Debug, Clone, Default)]
pub struct ValidationContext {
    pub capabilities: Vec<DestinationCapability>,
    pub tiktok: Option<TiktokRoute>,
}

impl ValidationContext {
    #[must_use]
    pub fn new(capabilities: Vec<DestinationCapability>) -> Self {
        Self {
            capabilities,
            tiktok: None,
        }
    }

    #[must_use]
    pub fn with_tiktok(mut self, tiktok: TiktokRoute) -> Self {
        self.tiktok = Some(tiktok);
        self
    }

    fn capability(&self, destination: &str) -> Option<&DestinationCapability> {
        self.capabilities
            .iter()
            .find(|row| row.platform.eq_ignore_ascii_case(destination))
    }
}

/// One destination that passed validation, with everything the job needs to
/// publish it later without re-reading configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedTarget {
    pub destination: String,
    /// The caption this destination publishes.
    pub caption: String,
    /// The visibility level that will actually be used, when one is known.
    /// `None` means "the destination's own default".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    /// The route that will publish (`api`, `tiktok_browser`, …).
    pub route: String,
    /// Advisories that do not block: a requested level that publishes publicly
    /// anyway, a missing credential that the publish attempt will report.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<String>,
}

/// One destination that failed validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedTarget {
    pub destination: String,
    pub refusal: Refusal,
}

/// The result of validating a request.
///
/// `accepted` and `rejected` are both reported: a request that publishes to two
/// of three destinations is a partial success a caller must be able to see, not
/// an all-or-nothing answer. `refusals` carries the request-level refusals that
/// are not about one destination (an empty target list, a duplicate).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Validation {
    pub accepted: Vec<AcceptedTarget>,
    pub rejected: Vec<RejectedTarget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refusals: Vec<Refusal>,
}

impl Validation {
    /// True when the request may create a job: at least one target accepted and
    /// no request-level refusal.
    #[must_use]
    pub fn is_publishable(&self) -> bool {
        !self.accepted.is_empty() && self.refusals.is_empty()
    }

    /// Every refusal, request-level first, then per destination in request order.
    #[must_use]
    pub fn all_refusals(&self) -> Vec<&Refusal> {
        self.refusals
            .iter()
            .chain(self.rejected.iter().map(|row| &row.refusal))
            .collect()
    }
}

/// Validate a request against the caller's capabilities. Pure.
///
/// The order of the checks is the order a caller reads them in, and each one is
/// a different refusal: the request-level shape first (so a malformed request
/// never produces a pile of per-destination complaints), then each target in the
/// order it was given.
#[must_use]
pub fn validate(request: &PublishRequest, context: &ValidationContext) -> Validation {
    let mut validation = Validation::default();

    // ── Request-level shape ──────────────────────────────────────────────
    if request.targets.is_empty() {
        validation.refusals.push(Refusal::new(
            code::NO_TARGETS,
            "",
            "the request names no destinations, so it could publish nowhere",
        ));
        return validation;
    }

    let mut seen: Vec<String> = Vec::new();
    for target in &request.targets {
        let key = target.destination.trim().to_ascii_lowercase();
        if seen.contains(&key) {
            validation.refusals.push(Refusal::new(
                code::DUPLICATE_TARGET,
                key.clone(),
                format!("`{key}` is named more than once in one request"),
            ));
        } else {
            seen.push(key);
        }
    }

    if let Some(refusal) = content_shape_refusal(&request.content) {
        validation.refusals.push(refusal);
    }

    // A request-level refusal means the shape is wrong; per-destination
    // validation would only repeat it once per target.
    if !validation.refusals.is_empty() {
        return validation;
    }

    // ── Per destination, in request order ────────────────────────────────
    for target in &request.targets {
        match validate_target(request, target, context) {
            Ok(accepted) => validation.accepted.push(accepted),
            Err(refusal) => validation.rejected.push(RejectedTarget {
                destination: target.destination.trim().to_ascii_lowercase(),
                refusal,
            }),
        }
    }

    if validation.accepted.is_empty() {
        validation.refusals.push(Refusal::new(
            code::NO_TARGETS,
            "",
            "every destination in the request was refused, so the job could publish nowhere",
        ));
    }

    validation
}

/// The request-level content checks: media count, and media presence against the
/// content type.
fn content_shape_refusal(content: &Content) -> Option<Refusal> {
    let count = content.media.len();
    if count > content::MAX_MEDIA_ITEMS {
        return Some(Refusal::new(
            code::TOO_MANY_MEDIA,
            "",
            format!(
                "one post carries at most {} media items and this request has {count}; \
                 xPST refuses rather than dropping the extras",
                content::MAX_MEDIA_ITEMS
            ),
        ));
    }

    match content.content_type {
        ContentType::Text => {
            if count > 0 {
                return Some(Refusal::new(
                    code::MEDIA_UNEXPECTED,
                    "",
                    format!(
                        "a text post carries no media and this request has {count}; \
                         use content_type=image or video for a media post"
                    ),
                ));
            }
            if content.caption.trim().is_empty() {
                return Some(Refusal::new(
                    code::CAPTION_REQUIRED,
                    "",
                    "a text post IS its caption, and this one is empty",
                ));
            }
        }
        ContentType::Carousel => {
            if count < 2 {
                return Some(Refusal::new(
                    code::MEDIA_REQUIRED,
                    "",
                    format!(
                        "a carousel needs at least 2 media items and this request has {count}; \
                         use content_type=image or video for a single item"
                    ),
                ));
            }
        }
        ContentType::Video | ContentType::Image => {
            if count != 1 {
                return Some(Refusal::new(
                    code::MEDIA_REQUIRED,
                    "",
                    format!(
                        "a {} post carries exactly 1 media item and this request has {count}",
                        content.content_type.as_str()
                    ),
                ));
            }
        }
        ContentType::Thread => {
            // A thread has no sender in the shipped engine; the capability table
            // says so per destination. Refusing it here keeps the request honest
            // instead of letting every destination report the same gap.
            return Some(Refusal::new(
                code::CONTENT_TYPE_UNSUPPORTED,
                "",
                "a text-only thread has no sender in xPST; post the items as separate text posts",
            ));
        }
    }
    None
}

/// Validate one target. `Err` is the single decisive refusal for it.
fn validate_target(
    request: &PublishRequest,
    target: &PublishTarget,
    context: &ValidationContext,
) -> Result<AcceptedTarget, Refusal> {
    let destination = target.destination.trim().to_ascii_lowercase();

    // 1. Known destination. An unknown name is refused by name, never defaulted.
    let Some(profile) = content::content_profile(&destination) else {
        return Err(Refusal::new(
            code::UNKNOWN_DESTINATION,
            destination.clone(),
            format!(
                "`{destination}` is not a destination xPST publishes to; known destinations are {}",
                content::PUBLISH_DESTINATIONS.join(", ")
            ),
        ));
    };

    // 2. Declared but not implemented in this engine.
    if profile.implemented.is_empty() {
        return Err(Refusal::new(
            code::DESTINATION_NOT_IMPLEMENTED,
            destination.clone(),
            format!(
                "{} is declared but this engine has no publish path for it yet",
                profile.display_name
            ),
        ));
    }

    // 3. Enabled. A disabled destination is refused AS disabled, never as
    //    "unconfigured" — the operator turned it off on purpose.
    let capability = context.capability(&destination);
    if let Some(row) = capability {
        if !row.enabled {
            return Err(Refusal::new(
                code::PLATFORM_DISABLED,
                destination.clone(),
                format!(
                    "{} is disabled in the configuration; enable it before publishing there",
                    profile.display_name
                ),
            ));
        }
    }

    // 4. Content type. Validation reads `implemented`, never `declared`.
    if !profile.implemented.contains(&request.content.content_type) {
        return Err(Refusal::new(
            code::CONTENT_TYPE_UNSUPPORTED,
            destination.clone(),
            format!(
                "{} cannot publish {} posts; it publishes {}",
                profile.display_name,
                request.content.content_type.as_str(),
                implemented_list(profile)
            ),
        ));
    }

    // 5. Media transport. A local file cannot reach a destination that fetches
    //    its own media, and the destination's own requirement text is the
    //    sentence to quote.
    for source in &request.content.media {
        if source.transport() != profile.media_transport {
            let requirement = match profile.media_transport {
                MediaTransport::PublicUrl => {
                    "it fetches media from a public URL and cannot take a local file"
                }
                MediaTransport::LocalUpload => "it takes an uploaded file, not a URL",
            };
            return Err(Refusal::new(
                code::MEDIA_TRANSPORT,
                destination.clone(),
                format!(
                    "{} cannot take this media: {requirement}",
                    profile.display_name
                ),
            ));
        }
    }

    // 6. Caption limit. The number that caused the refusal is in the sentence.
    let caption = target.effective_caption(&request.content.caption);
    if let Some(limit) = content::text_limit(&destination) {
        let length = caption.chars().count();
        if length > limit {
            return Err(Refusal::new(
                code::CAPTION_TOO_LONG,
                destination.clone(),
                format!(
                    "{} accepts {limit} characters and this caption is {length}; \
                     xPST refuses rather than truncates — shorten it or set a per-destination caption",
                    profile.display_name
                ),
            ));
        }
    }

    // 7. Visibility. A level the route cannot honour is refused; a level the
    //    destination can never honour is an advisory (it publishes publicly).
    let route = visibility::publish_route(
        context.tiktok.as_ref(),
        &destination,
        target.visibility.as_deref(),
    );
    if let Some(sentence) = visibility::refusal(&destination, target.visibility.as_deref(), route) {
        return Err(Refusal::new(
            code::VISIBILITY_UNAVAILABLE,
            destination.clone(),
            sentence,
        ));
    }
    let mut advisories: Vec<String> = Vec::new();
    if let Some(sentence) = visibility::advisory(&destination, target.visibility.as_deref(), route)
    {
        advisories.push(sentence);
    }
    if let Some(row) = capability {
        if !row.authenticated && !row.auth_detail.is_empty() {
            advisories.push(row.auth_detail.clone());
        }
    }

    let level = visibility::support(&destination, route)
        .and_then(|row| row.level_for(target.visibility.as_deref()))
        .map(str::to_string);

    Ok(AcceptedTarget {
        destination,
        caption: caption.to_string(),
        visibility: level,
        route: route.to_string(),
        advisories,
    })
}

/// `video, image` — the implemented content types, in canonical order.
fn implemented_list(profile: &content::DestinationContentProfile) -> String {
    let names: Vec<&str> = content::CONTENT_TYPES
        .iter()
        .filter(|kind| profile.implemented.contains(kind))
        .map(|kind| kind.as_str())
        .collect();
    if names.is_empty() {
        "nothing".to_string()
    } else {
        names.join(", ")
    }
}
