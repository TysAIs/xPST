//! Honest failure reporting for the X path.
//!
//! Every refusal names its reason with a stable `X_*` code and, where the number
//! exists, the number: the measured character count for an over-length post, the
//! epoch second a rate limit lifts, the account that already published an asset.
//! A caller should never have to parse English to decide whether to retry, stop,
//! or ask the user to re-authenticate.
//!
//! `needs_reauth` is its own answer rather than a flavour of "unauthorized":
//! repeated retries against expired credentials are how a soft block becomes a
//! suspension, so the caller must be able to see that the only useful next step
//! is a human completing OAuth again.
//!
//! # The classifier the first version got wrong (`H-02`, `H-07`, `M-05`)
//!
//! * **`187` was matched by a substring.** `contains_duplicate_wording` treated
//!   *any* 403 whose body mentioned "duplicate" as a duplicate post — including
//!   a 403 that said "duplicate content policy violation", which is a *policy*
//!   refusal and a hard stop. The classification is now strictly code `187`.
//! * **Clock skew was a generic API error.** X answers code `135` when the
//!   OAuth timestamp is outside its window; the fix is NTP, not a retry, and a
//!   retry loop against a skewed clock burns the rate limit.
//! * **A suspended account looked retryable.** Code `64` is a suspension and
//!   `326` is a challenge: both are permanent until a human acts.
//! * **`215`/`220`/`261`/`453` were not re-auth.** They are: bad
//!   authentication data, protected-account access, app permissions, and app
//!   tier access respectively.
//! * **Only `x-rate-limit-reset` was read.** X also sends
//!   `x-user-limit-24hour-reset` and `x-app-limit-24hour-reset`, and a
//!   `Retry-After` that may be an HTTP date. The longest valid window wins,
//!   because under-waiting is what earns a second strike.

use serde_json::Value;

use xpst_provider::http::RetryAfter;

use crate::transport::{Response, TransportError};

/// Why an X publish or upload did not happen.
///
/// `PartialEq` only, not `Eq`: [`Self::VideoTooLong`] carries an `f64` duration,
/// and an `Eq` impl over a float would be a lie.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum XError {
    /// The credentials are missing, expired or revoked: a human must re-run the
    /// OAuth flow. Never retried automatically.
    #[error("X needs re-authorisation: {detail}")]
    NeedsReauth { detail: String },

    /// The system clock is outside X's OAuth timestamp window (code `135`).
    ///
    /// Not retryable: every retry is signed with the same skewed clock, so the
    /// only fix is to sync the clock.
    #[error("X rejected the OAuth timestamp as skewed: {detail}")]
    ClockSkew { detail: String },

    /// The account is suspended (code `64`). A permanent hard stop.
    #[error("X has suspended this account: {detail}")]
    AccountSuspended { detail: String },

    /// The account is locked or challenged (code `326`). A human must resolve it
    /// on x.com; retrying deepens it.
    #[error("X is challenging this account: {detail}")]
    ChallengeRequired { detail: String },

    /// X rate-limited the account. `reset_at` is the epoch second from the reset
    /// headers; `retry_after_seconds` is the longest declared window. Retrying
    /// before the reset is what turns a limit into a lock.
    #[error("X rate limit reached{}: {detail}", reset_suffix(.reset_at, .retry_after_seconds))]
    RateLimited {
        reset_at: Option<i64>,
        retry_after_seconds: Option<u64>,
        detail: String,
    },

    /// X refused the post because the same content already exists (code `187`).
    /// Nothing new was published; reporting success here would be a lie.
    #[error("X rejected the post as a duplicate: {detail}")]
    DuplicatePost { detail: String },

    /// The text is longer than X's weighted limit. Refused with the measured
    /// count — xPST never truncates a post into something the user did not
    /// write.
    #[error("text weighs {measured} units, over X's {limit}-unit limit")]
    TextTooLong { measured: usize, limit: usize },

    /// An empty post has nothing to publish.
    #[error("a text post cannot be empty")]
    TextEmpty,

    /// The caller set a cost cap and this post would exceed it. The link is
    /// never stripped to fit: the post is refused and the caller decides.
    #[error(
        "post would cost {} against a cap of {}",
        micros_usd(.planned_micros),
        micros_usd(.cap_micros)
    )]
    CostCapExceeded {
        planned_micros: u64,
        cap_micros: u64,
    },

    /// This asset was already published to a different X account within the
    /// documented window. X prohibits duplicative posts across accounts you
    /// operate, and violating it risks both accounts.
    #[error(
        "asset {asset_key:?} was already published to account {other_account:?} at {posted_at} \
         (window {window_seconds:?} s)"
    )]
    DuplicateAcrossAccounts {
        asset_key: String,
        other_account: String,
        posted_at: i64,
        window_seconds: Option<u64>,
    },

    /// A media post needs an asset identity so the cross-account duplicate rule
    /// can be enforced. Fails closed rather than publishing unchecked.
    #[error("a media post needs an asset key for cross-account duplicate detection")]
    AssetKeyRequired,

    /// The media file could not be read or sized.
    #[error("media could not be read: {detail}")]
    MediaIo { detail: String },

    /// X does not accept an empty media segment.
    #[error("media is empty; X requires at least one byte")]
    EmptyMedia,

    /// X cannot take this MIME type at all.
    #[error("X cannot publish {media_type}")]
    UnsupportedMediaType { media_type: String },

    /// The file is larger than its category allows.
    #[error("the {category} is {measured} bytes; X accepts at most {limit}")]
    MediaTooLarge {
        measured: u64,
        limit: u64,
        category: &'static str,
    },

    /// The video is longer than the account's ceiling.
    #[error("the video is {measured_s:.1}s; X accepts at most {limit_s}s")]
    VideoTooLong { measured_s: f64, limit_s: u32 },

    /// More images than one tweet may carry.
    #[error("{count} images in one tweet; X accepts at most {limit}")]
    TooManyMedia { count: usize, limit: usize },

    /// A video or GIF mixed with images, or more than one video/GIF.
    #[error("X cannot mix a video or GIF with images in one tweet")]
    MixedMediaNotSupported,

    /// An X response this crate does not have a more specific reading for.
    /// Still carries the status and, when present, X's own error code.
    #[error("X returned HTTP {status}{}: {detail}", code_suffix(.code))]
    Api {
        status: u16,
        code: Option<i64>,
        detail: String,
    },

    /// Media uploaded but X never stated it was processed, so the post was not
    /// attempted. `processing_info` was `pending`, `in_progress`, unreadable or
    /// absent for every bounded status check.
    ///
    /// Posting here would reference media that may not exist yet, so the upload
    /// is reported as unconfirmed instead. Not retryable in the automatic sense:
    /// a caller that wants another bounded wait should ask for it deliberately.
    #[error(
        "media {media_id} was not confirmed ready after {polls} status checks \
         (last state: {state}); refusing to post media that is still processing"
    )]
    MediaProcessingUnconfirmed {
        media_id: String,
        state: String,
        polls: usize,
    },

    /// `POST /2/tweets` was written and no answer came back, so the tweet may
    /// exist (`H-03`).
    ///
    /// X has no client idempotency key, so this is never retried blind: the
    /// caller inspects the account timeline first. `media_ids` is carried so the
    /// operator can find the upload.
    #[error(
        "POST /2/tweets was sent and no answer came back ({detail}); the post may exist. \
         Inspect the account timeline before retrying."
    )]
    Unconfirmed {
        detail: String,
        media_ids: Vec<String>,
    },

    /// The request never reached X, or no response came back at a stage where a
    /// lost request is harmless.
    #[error("transport failure: {detail}")]
    Transport { detail: String },
}

impl XError {
    /// The stable reason code. Tests and callers branch on this, never on the
    /// message text.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NeedsReauth { .. } => "X_NEEDS_REAUTH",
            Self::ClockSkew { .. } => "X_CLOCK_SKEW",
            Self::AccountSuspended { .. } => "X_ACCOUNT_SUSPENDED",
            Self::ChallengeRequired { .. } => "X_CHALLENGE_REQUIRED",
            Self::RateLimited { .. } => "X_RATE_LIMITED",
            Self::DuplicatePost { .. } => "X_DUPLICATE_POST",
            Self::TextTooLong { .. } => "X_TEXT_TOO_LONG",
            Self::TextEmpty => "X_TEXT_EMPTY",
            Self::CostCapExceeded { .. } => "X_COST_CAP_EXCEEDED",
            Self::DuplicateAcrossAccounts { .. } => crate::duplicate::CROSS_ACCOUNT_CODE,
            Self::AssetKeyRequired => "X_ASSET_KEY_REQUIRED",
            Self::MediaIo { .. } => "X_MEDIA_IO",
            Self::EmptyMedia => "X_EMPTY_MEDIA",
            Self::UnsupportedMediaType { .. } => "X_UNSUPPORTED_MEDIA_TYPE",
            Self::MediaTooLarge { .. } => "X_MEDIA_TOO_LARGE",
            Self::VideoTooLong { .. } => "X_VIDEO_TOO_LONG",
            Self::TooManyMedia { .. } => "X_TOO_MANY_MEDIA",
            Self::MixedMediaNotSupported => "X_MIXED_MEDIA",
            Self::MediaProcessingUnconfirmed { .. } => "X_MEDIA_UNCONFIRMED",
            Self::Unconfirmed { .. } => "X_POST_UNCONFIRMED",
            Self::Api { .. } => "X_API_ERROR",
            Self::Transport { .. } => "X_TRANSPORT_ERROR",
        }
    }

    /// Whether sending the same request again could succeed without a human or
    /// a policy change.
    ///
    /// Rate limits and transport failures are the only automatic retries: auth
    /// needs a person, a duplicate never becomes unique, a cost cap is a
    /// decision, and an unconfirmed post must be read back first.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(self, Self::RateLimited { .. } | Self::Transport { .. })
    }

    /// Whether a human must complete authentication before any retry.
    #[must_use]
    pub const fn needs_reauth(&self) -> bool {
        matches!(self, Self::NeedsReauth { .. })
    }

    /// Whether the account is in a state only a human can clear.
    #[must_use]
    pub const fn needs_human(&self) -> bool {
        matches!(
            self,
            Self::NeedsReauth { .. }
                | Self::ClockSkew { .. }
                | Self::AccountSuspended { .. }
                | Self::ChallengeRequired { .. }
        )
    }

    /// The epoch second the rate limit lifts, when X told us.
    #[must_use]
    pub const fn rate_limit_reset(&self) -> Option<i64> {
        match self {
            Self::RateLimited { reset_at, .. } => *reset_at,
            _ => None,
        }
    }

    /// The declared wait, in seconds, when X told us.
    #[must_use]
    pub const fn retry_after_seconds(&self) -> Option<u64> {
        match self {
            Self::RateLimited {
                retry_after_seconds,
                ..
            } => *retry_after_seconds,
            _ => None,
        }
    }

    /// Whether this error is a policy refusal made before any network call —
    /// no money was spent and nothing was sent.
    #[must_use]
    pub const fn is_preflight_refusal(&self) -> bool {
        matches!(
            self,
            Self::TextTooLong { .. }
                | Self::TextEmpty
                | Self::CostCapExceeded { .. }
                | Self::DuplicateAcrossAccounts { .. }
                | Self::AssetKeyRequired
                | Self::EmptyMedia
                | Self::UnsupportedMediaType { .. }
                | Self::MediaTooLarge { .. }
                | Self::VideoTooLong { .. }
                | Self::TooManyMedia { .. }
                | Self::MixedMediaNotSupported
        )
    }
}

fn reset_suffix(reset_at: &Option<i64>, retry_after: &Option<u64>) -> String {
    match (*reset_at, *retry_after) {
        (Some(at), _) => format!(" (resets at {at})"),
        (None, Some(seconds)) => format!(" (retry after {seconds}s)"),
        (None, None) => String::new(),
    }
}

fn code_suffix(code: &Option<i64>) -> String {
    code.map_or_else(String::new, |code| format!(" (X code {code})"))
}

/// Translate a non-2xx response into the most specific honest error.
///
/// The order matters: a code that names a *state* (suspension, challenge, clock
/// skew) outranks the status, because X answers several of them with 403 and a
/// caller that retried a suspension would deepen it.
#[must_use]
pub fn from_response(response: &Response) -> XError {
    let detail = truncate(&response.body_text(), 500);
    let code = first_error_code(&response.body);

    // Codes that name a state, whatever the status.
    match code {
        Some(135) => {
            return XError::ClockSkew {
                detail: format!(
                    "{detail} — the system clock is outside X's OAuth timestamp window; sync NTP \
                     and retry"
                ),
            }
        }
        Some(64) => return XError::AccountSuspended { detail },
        Some(326) => return XError::ChallengeRequired { detail },
        Some(187) => return XError::DuplicatePost { detail },
        Some(215 | 220 | 261 | 453) => {
            return XError::NeedsReauth {
                detail: format!("{detail}{}", reauth_hint(code)),
            }
        }
        Some(88) => return rate_limited(response, detail),
        _ => {}
    }

    match response.status {
        401 => XError::NeedsReauth { detail },
        429 => rate_limited(response, detail),
        _ => XError::Api {
            status: response.status,
            code,
            detail,
        },
    }
}

/// The remediation a specific re-auth code deserves.
fn reauth_hint(code: Option<i64>) -> &'static str {
    match code {
        Some(453) => " — attach the app to a Project and check its tier access",
        Some(261) => " — enable Read and Write permissions on the app, then regenerate the tokens",
        Some(215) => " — the consumer key or secret is wrong; re-enter the OAuth 1.0a quartet",
        Some(220) => " — the account is protected; the access token cannot read or write it",
        _ => "",
    }
}

/// The longest rate-limit window X declared on one response, in
/// milliseconds (`C-09`).
///
/// X sends up to three reset headers — `x-user-limit-24hour-reset`,
/// `x-app-limit-24hour-reset`, `x-rate-limit-reset`, all Unix epoch
/// seconds — plus `Retry-After`, which may be delta-seconds or an
/// RFC 9110 HTTP date. The answer is `max(retry_after, reset_at - now)`
/// over every header present, because under-waiting is what earns a
/// second strike. A reset already in the past contributes zero, never a
/// negative wait. `None` only when the response carried no usable
/// rate-limit header at all.
#[must_use]
pub fn rate_limit_retry_after_ms(response: &Response, now: std::time::SystemTime) -> Option<i64> {
    let now_ms = now
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default();
    let mut best: Option<i64> = None;
    let mut consider = |candidate: i64| {
        best = Some(best.map_or(candidate, |current: i64| current.max(candidate)));
    };
    for name in [
        "x-user-limit-24hour-reset",
        "x-app-limit-24hour-reset",
        "x-rate-limit-reset",
    ] {
        if let Some(value) = response.header(name) {
            if let Ok(reset_s) = value.trim().parse::<i64>() {
                consider(reset_s.saturating_mul(1000).saturating_sub(now_ms).max(0));
            }
        }
    }
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("retry-after") {
            if let Some(parsed) = RetryAfter::parse(value) {
                consider(parsed.delay_ms(now).max(0));
            }
        }
    }
    best
}

/// The latest reset instant X declared, in epoch seconds (`C-09`).
fn rate_limit_reset_at(response: &Response) -> Option<i64> {
    let mut reset_at: Option<i64> = None;
    for name in [
        "x-user-limit-24hour-reset",
        "x-app-limit-24hour-reset",
        "x-rate-limit-reset",
    ] {
        if let Some(value) = response.header(name) {
            if let Ok(parsed) = value.trim().parse::<i64>() {
                reset_at = Some(reset_at.map_or(parsed, |current: i64| current.max(parsed)));
            }
        }
    }
    reset_at
}

/// A rate limit with the longest declared window.
fn rate_limited(response: &Response, detail: String) -> XError {
    let now = std::time::SystemTime::now();
    let retry_after_seconds = rate_limit_retry_after_ms(response, now)
        .map(|ms| u64::try_from((ms.max(0) + 999) / 1000).unwrap_or(u64::MAX));
    XError::RateLimited {
        reset_at: rate_limit_reset_at(response),
        retry_after_seconds,
        detail,
    }
}

fn first_error_code(body: &[u8]) -> Option<i64> {
    let value: Value = serde_json::from_slice(body).ok()?;
    value
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(|error| error.get("code"))
        .and_then(Value::as_i64)
        .or_else(|| value.get("code").and_then(Value::as_i64))
        // v2 nests the code under `detail` for some errors.
        .or_else(|| {
            value
                .get("detail")
                .and_then(|detail| detail.get("code"))
                .and_then(Value::as_i64)
        })
}

fn micros_usd(micros: &u64) -> String {
    crate::cost::format_micros(*micros)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}

/// The `XError` for a transport failure at a stage where a lost request is
/// harmless.
#[must_use]
pub fn from_transport(error: &TransportError) -> XError {
    XError::Transport {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthorized_is_a_needs_reauth_answer() {
        let error = from_response(&Response::new(401, "Unauthorized"));
        assert_eq!(error.code(), "X_NEEDS_REAUTH");
        assert!(error.needs_reauth());
        assert!(!error.retryable());
    }

    #[test]
    fn duplicate_status_187_is_not_a_generic_api_error() {
        let body =
            r#"{"detail":"Forbidden","errors":[{"code":187,"message":"Status is a duplicate."}]}"#;
        let error = from_response(&Response::new(403, body));
        assert_eq!(error.code(), "X_DUPLICATE_POST");
        assert!(!error.retryable());
    }

    /// `H-02`: a 403 that merely *mentions* "duplicate" is not a duplicate post.
    #[test]
    fn a_403_mentioning_duplicate_without_code_187_is_not_a_duplicate() {
        let body = r#"{"detail":"Forbidden","errors":[{"code":385,"message":"duplicate content policy violation"}]}"#;
        let error = from_response(&Response::new(403, body));
        assert_eq!(
            error.code(),
            "X_API_ERROR",
            "only code 187 is a duplicate post"
        );
        assert!(!matches!(error, XError::DuplicatePost { .. }));
    }

    #[test]
    fn rate_limit_keeps_the_reset_time() {
        let response =
            Response::new(429, "Too Many Requests").with_header("x-rate-limit-reset", "1780000000");
        let error = from_response(&response);
        assert_eq!(error.code(), "X_RATE_LIMITED");
        assert_eq!(error.rate_limit_reset(), Some(1_780_000_000));
        assert!(error.retryable());
    }

    /// `H-02`: the 24-hour reset headers are read too, and the longest wins.
    #[test]
    fn the_24_hour_reset_headers_are_read_and_the_longest_wins() {
        let response = Response::new(429, "Too Many Requests")
            .with_header("x-rate-limit-reset", "1780000000")
            .with_header("x-user-limit-24hour-reset", "1780100000")
            .with_header("x-app-limit-24hour-reset", "1780050000");
        let error = from_response(&response);
        assert_eq!(error.rate_limit_reset(), Some(1_780_100_000));
    }

    /// `H-02`: an HTTP-date `Retry-After` produces a window.
    #[test]
    fn an_http_date_retry_after_produces_a_window() {
        let response = Response::new(429, "Too Many Requests")
            .with_header("Retry-After", "Wed, 21 Oct 2026 07:28:00 GMT");
        let error = from_response(&response);
        assert!(
            error.retry_after_seconds().is_some(),
            "an HTTP-date Retry-After must produce a window"
        );
    }

    /// `H-07`: code 135 is clock skew, not a generic error.
    #[test]
    fn code_135_is_clock_skew() {
        let body = r#"{"errors":[{"code":135,"message":"Timestamp out of bounds"}]}"#;
        let error = from_response(&Response::new(401, body));
        assert_eq!(error.code(), "X_CLOCK_SKEW");
        assert!(error.needs_human());
        assert!(!error.retryable());
        assert!(error.to_string().contains("skewed"));
    }

    /// `M-05`: a suspension and a challenge are permanent hard stops.
    #[test]
    fn a_suspension_and_a_challenge_are_hard_stops() {
        let suspended = from_response(&Response::new(
            403,
            r#"{"errors":[{"code":64,"message":"suspended"}]}"#,
        ));
        assert_eq!(suspended.code(), "X_ACCOUNT_SUSPENDED");
        assert!(suspended.needs_human());
        assert!(!suspended.retryable());

        let challenged = from_response(&Response::new(
            403,
            r#"{"errors":[{"code":326,"message":"locked"}]}"#,
        ));
        assert_eq!(challenged.code(), "X_CHALLENGE_REQUIRED");
        assert!(challenged.needs_human());
    }

    /// `M-05`: the re-auth codes each carry their own remediation.
    #[test]
    fn the_reauth_codes_are_recognised_with_their_hints() {
        for (code, hint) in [
            (215, "consumer key"),
            (220, "protected"),
            (261, "Read and Write"),
            (453, "Project"),
        ] {
            let body = format!(r#"{{"errors":[{{"code":{code},"message":"auth"}}]}}"#);
            let error = from_response(&Response::new(403, body.as_bytes().to_vec()));
            assert_eq!(error.code(), "X_NEEDS_REAUTH", "code {code}");
            assert!(
                error.to_string().contains(hint),
                "code {code} must name its fix ({hint}): {error}"
            );
        }
    }

    /// `H-02`: code 88 is a rate limit even on a non-429 status.
    #[test]
    fn code_88_is_a_rate_limit() {
        let body = r#"{"errors":[{"code":88,"message":"Rate limit exceeded"}]}"#;
        let error = from_response(&Response::new(403, body));
        assert_eq!(error.code(), "X_RATE_LIMITED");
        assert!(error.retryable());
    }

    #[test]
    fn unknown_status_is_reported_with_the_number() {
        let error = from_response(&Response::new(500, "internal"));
        assert_eq!(error.code(), "X_API_ERROR");
        assert!(matches!(error, XError::Api { status: 500, .. }));
    }

    #[test]
    fn an_unconfirmed_post_is_never_retryable() {
        let error = XError::Unconfirmed {
            detail: "no answer".to_string(),
            media_ids: vec!["1".to_string()],
        };
        assert_eq!(error.code(), "X_POST_UNCONFIRMED");
        assert!(!error.retryable());
        assert!(error.to_string().contains("timeline"));
    }

    #[test]
    fn the_media_refusals_are_preflight_refusals() {
        for error in [
            XError::UnsupportedMediaType {
                media_type: "application/pdf".to_string(),
            },
            XError::MediaTooLarge {
                measured: 10,
                limit: 5,
                category: "image",
            },
            XError::VideoTooLong {
                measured_s: 200.0,
                limit_s: 140,
            },
            XError::TooManyMedia { count: 5, limit: 4 },
            XError::MixedMediaNotSupported,
        ] {
            assert!(error.is_preflight_refusal(), "{error:?}");
            assert!(!error.retryable(), "{error:?}");
        }
    }
}
