//! What Meta's answer actually means.
//!
//! Every failure this crate reports is one of the outcomes below. That is the
//! point: "the request failed" is not an error message a person or an agent can
//! act on, and several of Meta's failures are *not* errors in the obvious sense
//! — a login wall is served with HTTP 200 and an HTML body, and a throttle is
//! sometimes only visible as a numeric error code.
//!
//! The classification order matters and is deliberate:
//!
//! 1. **HTML body.** Meta serves a login wall as `text/html` with status 200.
//!    Parsing it as JSON produces "expected value at line 1 column 1", which
//!    reads like a malformed response instead of "your session is not accepted".
//! 2. **Challenge.** `ChallengeRequired` / `checkpoint_required` means the
//!    account is being asked to prove it is human. It must not be folded into
//!    "rate limited": the fix is a human in a browser, and retrying deepens it.
//! 3. **Feedback required.** The account must resolve something in the app (a
//!    policy notice, a checkpoint) before it can publish again.
//! 4. **Rate limit.** HTTP 429, a `Retry-After` header, one of Meta's throttle
//!    codes, or a Business-Use-Case usage header that says the account is over
//!    its allowance — the numeric signals are the only ones on some Graph
//!    publishing throttles, where no wording says "rate limit".
//! 5. **Auth.** `190` (with its subcodes telling *why*), `10`/`200..=299`
//!    (a permission the app does not hold), or a 401.
//! 6. Everything else, each with its own name rather than a generic failure.
//!
//! The Threads API is the same Graph family as Instagram's, so the error
//! envelope (`{"error": {"message", "code", "error_subcode", "is_transient"}}`)
//! and the throttle/auth code families are shared. The wording is Threads'.

use serde_json::Value;

use xpst_provider::http::RetryAfter;

use crate::transport::HttpResponse;

/// Meta error codes that mean "you are asking too often".
///
/// `4`, `17`, `32` and `613` are the classic Graph throttles. `80000`–`80008`
/// and `80014` are the Business-Use-Case family. `9` is the 24-hour publishing
/// cap (with subcode `2207042` naming it explicitly).
pub const META_THROTTLE_CODES: [i64; 14] = [
    4, 17, 32, 613, 9, 80000, 80001, 80002, 80003, 80004, 80005, 80006, 80007, 80008,
];

/// The BUC codes above `80008` that are still throttles.
pub const META_THROTTLE_EXTRA_CODES: [i64; 1] = [80014];

/// Subcodes that name a throttle in words.
pub const META_THROTTLE_SUBCODES: [i64; 1] = [2_207_042];

/// Codes that mean "temporarily blocked for policy" — a hard stop, not a retry.
pub const META_POLICY_BLOCK_CODES: [i64; 1] = [368];

/// Subcodes that mean "blocked as spam/abusive" — also a hard stop.
pub const META_POLICY_BLOCK_SUBCODES: [i64; 1] = [2_207_051];

/// `190` subcodes, each with its own remediation.
pub const AUTH_SUBCODE_EXPIRED: i64 = 463;
pub const AUTH_SUBCODE_PASSWORD_CHANGED: i64 = 460;
pub const AUTH_SUBCODE_APP_UNINSTALLED: i64 = 458;
pub const AUTH_SUBCODE_CHECKPOINT: i64 = 459;
pub const AUTH_SUBCODE_INVALID: i64 = 467;

/// How much of a provider body is kept in a message.
const DETAIL_LIMIT: usize = 400;

/// The classified meaning of one provider answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseOutcome {
    /// 2xx and the body is a JSON payload without an error object.
    Success,
    /// Meta asked us to slow down, with whatever window it declared.
    RateLimited {
        retry_after_seconds: Option<u64>,
        detail: String,
    },
    /// The account has something to resolve in the app before it can publish.
    FeedbackRequired { detail: String },
    /// A human has to clear a challenge/checkpoint; retrying makes it worse.
    ChallengeRequired { detail: String },
    /// An HTML page where an API payload was expected (the login wall).
    LoginWall { detail: String },
    /// The token or session was refused, with the reason when Meta named one.
    AuthRejected {
        detail: String,
        /// The `190` subcode, when there was one (`463` expired, `460` password
        /// changed, `458` app uninstalled, `467` invalid).
        subcode: Option<i64>,
        /// The permission Meta says is missing (`10` / `200..=299`).
        missing_permission: Option<String>,
    },
    /// The container/media does not exist (or is not visible to this token).
    NotFound { detail: String },
    /// Meta answered 5xx.
    ServerError { status: u16, detail: String },
    /// Meta answered 2xx with `error.is_transient == true`: the same request may
    /// succeed shortly. Retryable on a read; **unconfirmed** on
    /// `threads_publish`, because a transient failure there may still have
    /// committed.
    TransientError {
        code: Option<i64>,
        subcode: Option<i64>,
        detail: String,
    },
    /// A 2xx with a body that is neither JSON nor HTML.
    MalformedBody { detail: String },
    /// A well-formed Meta error that no rule above claimed.
    ApiError {
        code: Option<i64>,
        subcode: Option<i64>,
        detail: String,
    },
    /// A non-2xx answer with no JSON error envelope and no HTML.
    UnexpectedStatus { status: u16, detail: String },
}

impl ResponseOutcome {
    /// Whether this outcome means the request was answered successfully.
    #[must_use]
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Success)
    }

    /// Whether sending the identical request again could succeed.
    ///
    /// `RateLimited`, `ServerError` and `TransientError` are the retryable set.
    /// A challenge, a policy block, an auth refusal and a permission gap are
    /// not: retrying reproduces them.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::ServerError { .. } | Self::TransientError { .. }
        )
    }

    /// Whether a human must act before any retry can succeed.
    #[must_use]
    pub fn needs_human(&self) -> bool {
        matches!(
            self,
            Self::ChallengeRequired { .. }
                | Self::FeedbackRequired { .. }
                | Self::LoginWall { .. }
                | Self::AuthRejected { .. }
        )
    }

    /// Stable machine label, used in logs and in [`crate::PublishError`]'s text.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Success => "ok",
            Self::RateLimited { .. } => "rate_limited",
            Self::FeedbackRequired { .. } => "feedback_required",
            Self::ChallengeRequired { .. } => "challenge_required",
            Self::LoginWall { .. } => "login_wall",
            Self::AuthRejected { .. } => "auth_rejected",
            Self::NotFound { .. } => "not_found",
            Self::ServerError { .. } => "server_error",
            Self::TransientError { .. } => "transient_error",
            Self::MalformedBody { .. } => "malformed_body",
            Self::ApiError { .. } => "api_error",
            Self::UnexpectedStatus { .. } => "unexpected_status",
        }
    }

    /// Stable machine code for surfaces that branch on the failure.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Success => "threads.ok",
            Self::RateLimited { .. } => "threads.rate_limited",
            Self::FeedbackRequired { .. } => "threads.feedback_required",
            Self::ChallengeRequired { .. } => "threads.challenge_required",
            Self::LoginWall { .. } => "threads.login_wall",
            Self::AuthRejected { .. } => "threads.auth_rejected",
            Self::NotFound { .. } => "threads.not_found",
            Self::ServerError { .. } => "threads.server_error",
            Self::TransientError { .. } => "threads.transient_error",
            Self::MalformedBody { .. } => "threads.malformed_body",
            Self::ApiError { .. } => "threads.api_error",
            Self::UnexpectedStatus { .. } => "threads.unexpected_status",
        }
    }

    /// The provider text that produced this outcome, when there is one.
    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Success => None,
            Self::RateLimited { detail, .. }
            | Self::FeedbackRequired { detail }
            | Self::ChallengeRequired { detail }
            | Self::LoginWall { detail }
            | Self::AuthRejected { detail, .. }
            | Self::NotFound { detail }
            | Self::MalformedBody { detail }
            | Self::TransientError { detail, .. }
            | Self::ApiError { detail, .. } => Some(detail),
            Self::ServerError { detail, .. } | Self::UnexpectedStatus { detail, .. } => {
                Some(detail)
            }
        }
    }

    /// One sentence a person can act on.
    ///
    /// This is not a log line: it is what a refusal or a failure tells the user,
    /// so it names the fix where there is one.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::Success => "Threads accepted the request.".to_string(),
            Self::RateLimited {
                retry_after_seconds,
                ..
            } => match retry_after_seconds {
                Some(seconds) => format!(
                    "Threads is throttling this account and asked for a {seconds}s pause. \
                     Wait it out — retrying sooner extends the window."
                ),
                None => "Threads is throttling this account (250 posts per 24 hours). Wait \
                         before retrying; repeated attempts extend the window."
                    .to_string(),
            },
            Self::FeedbackRequired { .. } => "Threads wants something resolved on the account \
                (a policy notice or a checkpoint) before it will publish again. Open the \
                Threads app, clear the prompt, then retry."
                .to_string(),
            Self::ChallengeRequired { .. } => "Threads is challenging this account (\"It was \
                me\" / checkpoint). Open threads.net or the app, clear the challenge, then \
                retry. Repeated automated retries make the challenge worse."
                .to_string(),
            Self::LoginWall { .. } => "Threads answered with a web login page instead of an \
                API response, so this session is not accepted. Re-authenticate and retry."
                .to_string(),
            Self::AuthRejected {
                subcode,
                missing_permission,
                ..
            } => {
                if let Some(permission) = missing_permission {
                    return format!(
                        "The Meta app is missing the `{permission}` permission, so this token \
                         cannot publish. Add it to the app in the Meta developer console, then \
                         re-authenticate — re-authenticating with the same app reproduces this."
                    );
                }
                match *subcode {
                    Some(AUTH_SUBCODE_EXPIRED) => "The Threads access token expired. \
                        Re-authenticate and retry."
                        .to_string(),
                    Some(AUTH_SUBCODE_PASSWORD_CHANGED) => "The Threads account's password \
                        changed, which invalidated every session. Re-authenticate and retry."
                        .to_string(),
                    Some(AUTH_SUBCODE_APP_UNINSTALLED) => "The Meta app was uninstalled from the \
                        account, so its token no longer works. Reinstall the app and \
                        re-authenticate."
                        .to_string(),
                    Some(AUTH_SUBCODE_INVALID) => "The Threads access token is not valid. \
                        Re-authenticate and retry."
                        .to_string(),
                    _ => "Threads refused the access token. Re-authenticate and retry.".to_string(),
                }
            }
            Self::NotFound { .. } => "Threads does not know that container or media id for \
                this account."
                .to_string(),
            Self::ServerError { status, .. } => {
                format!("Threads returned HTTP {status}. That is Meta's side; retry later.")
            }
            Self::TransientError { .. } => "Threads reported a transient failure, so the same \
                request may succeed shortly. Retry after a short pause."
                .to_string(),
            Self::MalformedBody { .. } => "Threads returned a 2xx response that is not JSON. \
                The request reached something that is not the publishing API."
                .to_string(),
            Self::ApiError { code, .. } => match code {
                Some(code) => format!("Threads rejected the request with error code {code}."),
                None => "Threads rejected the request.".to_string(),
            },
            Self::UnexpectedStatus { status, .. } => {
                format!("Threads answered HTTP {status} with no API error payload.")
            }
        }
    }
}

/// Classify one provider answer.
#[must_use]
pub fn classify(response: &HttpResponse) -> ResponseOutcome {
    let body = response.body.as_str();

    if looks_like_html(body) {
        // A login wall is served with 200 (and sometimes 403). An HTML body on a
        // 5xx is a proxy or an error page, not a session problem, so it keeps
        // its status.
        if response.is_success() || response.status == 403 {
            return ResponseOutcome::LoginWall { detail: head(body) };
        }
        return ResponseOutcome::ServerError {
            status: response.status,
            detail: head(body),
        };
    }

    let error = error_object(body);

    if let Some(error) = &error {
        let message = string_field(error, "message");
        let code = i64_field(error, "code");
        let subcode = i64_field(error, "error_subcode");
        let haystack = searchable(error);

        if contains_any(&haystack, &CHALLENGE_MARKERS) {
            return ResponseOutcome::ChallengeRequired {
                detail: head(&message),
            };
        }
        if contains_any(&haystack, &FEEDBACK_MARKERS) {
            return ResponseOutcome::FeedbackRequired {
                detail: head(&message),
            };
        }

        // A policy block is a hard stop and outranks the throttle rules: `368`
        // and `2207051` are what an account gets for posting too fast *and*
        // being flagged, and retrying either one deepens it.
        if code.is_some_and(|code| META_POLICY_BLOCK_CODES.contains(&code))
            || subcode.is_some_and(|subcode| META_POLICY_BLOCK_SUBCODES.contains(&subcode))
        {
            return ResponseOutcome::FeedbackRequired {
                detail: head(&message),
            };
        }

        if response.status == 429
            || code.is_some_and(is_throttle_code)
            || subcode.is_some_and(|subcode| META_THROTTLE_SUBCODES.contains(&subcode))
            || contains_any(&haystack, &RATE_LIMIT_MARKERS)
        {
            return ResponseOutcome::RateLimited {
                retry_after_seconds: retry_after(response, &haystack),
                detail: head(&message),
            };
        }

        // `190` is the OAuth family: the token is refused, and the subcode says
        // why. `459` is a checkpoint, which is a challenge rather than a
        // re-authentication.
        if code == Some(190) {
            if subcode == Some(AUTH_SUBCODE_CHECKPOINT) {
                return ResponseOutcome::ChallengeRequired {
                    detail: head(&message),
                };
            }
            return ResponseOutcome::AuthRejected {
                detail: head(&message),
                subcode,
                missing_permission: None,
            };
        }
        // `10` and `200..=299` are permission errors: the app does not hold the
        // scope this call needs.
        if code == Some(10) || code.is_some_and(|code| (200..=299).contains(&code)) {
            return ResponseOutcome::AuthRejected {
                detail: head(&message),
                subcode,
                missing_permission: missing_permission(error, &haystack),
            };
        }
        if response.status == 401 || contains_any(&haystack, &AUTH_MARKERS) {
            return ResponseOutcome::AuthRejected {
                detail: head(&message),
                subcode,
                missing_permission: None,
            };
        }
        if response.status == 404 || code == Some(803) || (code == Some(100) && subcode == Some(33))
        {
            return ResponseOutcome::NotFound {
                detail: head(&message),
            };
        }
        // A 5xx is Meta's side whatever the envelope says: a gateway error page
        // that happens to be JSON must not be reported as a permanent API
        // rejection.
        if (500..600).contains(&response.status) {
            return ResponseOutcome::ServerError {
                status: response.status,
                detail: head(&message),
            };
        }
        if bool_field(error, "is_transient") == Some(true) {
            return ResponseOutcome::TransientError {
                code,
                subcode,
                detail: head(&message),
            };
        }
        return ResponseOutcome::ApiError {
            code,
            subcode,
            detail: head(&message),
        };
    }

    if response.is_success() {
        if serde_json::from_str::<Value>(body).is_ok() {
            return ResponseOutcome::Success;
        }
        return ResponseOutcome::MalformedBody { detail: head(body) };
    }

    match response.status {
        429 => ResponseOutcome::RateLimited {
            retry_after_seconds: retry_after(response, ""),
            detail: head(body),
        },
        401 | 403 => ResponseOutcome::AuthRejected {
            detail: head(body),
            subcode: None,
            missing_permission: None,
        },
        404 => ResponseOutcome::NotFound { detail: head(body) },
        status if (500..600).contains(&status) => ResponseOutcome::ServerError {
            status,
            detail: head(body),
        },
        status => ResponseOutcome::UnexpectedStatus {
            status,
            detail: head(body),
        },
    }
}

/// Whether a code is one of Meta's throttle codes.
#[must_use]
pub fn is_throttle_code(code: i64) -> bool {
    META_THROTTLE_CODES.contains(&code) || META_THROTTLE_EXTRA_CODES.contains(&code)
}

/// Whether a body is an HTML document rather than an API payload.
///
/// Only the head is examined: a JSON body that happens to contain `<html>` in a
/// text must not be mistaken for a login page.
#[must_use]
pub fn looks_like_html(body: &str) -> bool {
    let head: String = body.trim_start().chars().take(512).collect();
    let head = head.to_ascii_lowercase();
    head.starts_with("<!doctype") || head.starts_with("<html")
}

/// Session/challenge wording Meta uses on the web path.
const CHALLENGE_MARKERS: [&str; 4] = [
    "challenge_required",
    "challenge required",
    "checkpoint_required",
    "checkpoint required",
];

/// The account must resolve something in the app.
const FEEDBACK_MARKERS: [&str; 3] = ["feedback_required", "feedback required", "feedbackrequired"];

/// Providers that say "rate limit" in words.
const RATE_LIMIT_MARKERS: [&str; 3] = ["too many requests", "rate limit", "rate-limit"];

/// Token/session refusal wording (used only when no error code is present).
const AUTH_MARKERS: [&str; 4] = [
    "access token",
    "session has expired",
    "session is invalid",
    "login_required",
];

/// The error object of a Graph payload, if the payload is one.
fn error_object(body: &str) -> Option<Value> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let error = parsed.get("error")?;
    error.is_object().then(|| error.clone())
}

/// Everything in an error object, lowercased, for marker matching.
///
/// Meta puts the real wording in different fields per product (`message`,
/// `type`, `error_user_msg`, `error_data`), so matching only `message` misses
/// cases the platform clearly names.
fn searchable(error: &Value) -> String {
    let mut buffer = String::new();
    collect_strings(error, &mut buffer);
    buffer.to_ascii_lowercase()
}

fn collect_strings(value: &Value, buffer: &mut String) {
    match value {
        Value::String(text) => {
            buffer.push_str(text);
            buffer.push(' ');
        }
        Value::Object(map) => {
            for (key, value) in map {
                buffer.push_str(key);
                buffer.push(' ');
                collect_strings(value, buffer);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_strings(item, buffer);
            }
        }
        _ => {}
    }
}

fn string_field(error: &Value, field: &str) -> String {
    error
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn i64_field(error: &Value, field: &str) -> Option<i64> {
    error.get(field).and_then(Value::as_i64)
}

fn bool_field(error: &Value, field: &str) -> Option<bool> {
    error.get(field).and_then(Value::as_bool)
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// The permission a `10`/`2xx` error names, when Meta said which one.
///
/// Meta's own sentence is `(#10) Application does not have permission for this
/// action` and, for a scope gap, `… requires the threads_content_publish
/// permission`. The scope name is the actionable half, so it is extracted when
/// present rather than paraphrased.
fn missing_permission(error: &Value, haystack: &str) -> Option<String> {
    const KNOWN: [&str; 5] = [
        "threads_content_publish",
        "threads_basic",
        "threads_manage_insights",
        "threads_manage_replies",
        "threads_read_replies",
    ];
    if let Some(found) = KNOWN.iter().find(|scope| haystack.contains(**scope)) {
        return Some((*found).to_string());
    }
    // `error_data.details` sometimes carries the scope in prose.
    error
        .get("error_data")
        .and_then(|data| data.get("details"))
        .and_then(Value::as_str)
        .and_then(|details| {
            let lowered = details.to_ascii_lowercase();
            KNOWN
                .iter()
                .find(|scope| lowered.contains(**scope))
                .map(|scope| (*scope).to_string())
        })
}

/// The declared pause, from the header first and the body second.
///
/// Both RFC 9110 forms are accepted: delta-seconds, which Meta sends, and an
/// HTTP date, which an intermediary in front of it may substitute.
fn retry_after(response: &HttpResponse, haystack: &str) -> Option<u64> {
    let now = std::time::SystemTime::now();
    let from_header = response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .filter_map(|(_, value)| RetryAfter::parse(value))
        .map(|parsed| parsed.delay(now).as_secs())
        .max();
    if from_header.is_some() {
        return from_header;
    }
    if let Some(seconds) = parse_retry_after_text(haystack) {
        return Some(seconds);
    }
    // Meta's Business-Use-Case usage headers carry the wait in minutes when no
    // `Retry-After` is present. `estimated_time_to_regain_access` is the field
    // that names it.
    usage_header_wait_seconds(response)
}

/// `Retry-After: 900` / `retry after 900` inside a body or message.
fn parse_retry_after_text(text: &str) -> Option<u64> {
    let lowered = text.to_ascii_lowercase();
    let marker = lowered
        .find("retry-after")
        .or_else(|| lowered.find("retry after"))?;
    let rest = &lowered[marker..];
    let digits: String = rest
        .chars()
        .skip_while(|ch| !ch.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// The wait Meta's usage headers declare, in seconds.
///
/// `X-Business-Use-Case-Usage` and `X-App-Usage` are JSON objects keyed by
/// business-use-case id (or `call_count`/`total_time`/`total_cputime` for the
/// app header). Each entry may carry `estimated_time_to_regain_access` in
/// **minutes**; the longest one wins, because under-waiting is what earns a
/// second strike.
#[must_use]
pub fn usage_header_wait_seconds(response: &HttpResponse) -> Option<u64> {
    let mut longest: Option<u64> = None;
    for name in [
        "x-business-use-case-usage",
        "x-app-usage",
        "x-ad-account-usage",
    ] {
        let Some(raw) = response.header(name) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        collect_regain_access(&parsed, &mut longest);
    }
    longest
}

fn collect_regain_access(value: &Value, longest: &mut Option<u64>) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                if key == "estimated_time_to_regain_access" {
                    if let Some(minutes) = entry.as_u64() {
                        let seconds = minutes.saturating_mul(60);
                        *longest = Some(longest.map_or(seconds, |current| current.max(seconds)));
                    }
                    continue;
                }
                collect_regain_access(entry, longest);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_regain_access(item, longest);
            }
        }
        _ => {}
    }
}

/// Bounded, single-line excerpt of a provider body.
pub(crate) fn head(body: &str) -> String {
    let cleaned = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut excerpt: String = cleaned.chars().take(DETAIL_LIMIT).collect();
    if cleaned.chars().count() > DETAIL_LIMIT {
        excerpt.push('…');
    }
    excerpt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, headers: Vec<(&str, &str)>, body: &str) -> HttpResponse {
        HttpResponse::new(
            status,
            headers
                .into_iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body,
        )
    }

    #[test]
    fn html_on_200_is_a_login_wall() {
        let outcome = classify(&response(
            200,
            Vec::new(),
            "<!DOCTYPE html><html><head><title>Login • Threads</title></head></html>",
        ));
        assert!(matches!(outcome, ResponseOutcome::LoginWall { .. }));
        assert!(outcome.user_message().contains("login page"));
    }

    #[test]
    fn a_json_body_mentioning_html_is_not_a_login_wall() {
        let outcome = classify(&response(200, Vec::new(), r#"{"id":"17895695668004550"}"#));
        assert_eq!(outcome, ResponseOutcome::Success);
    }

    #[test]
    fn a_401_is_an_auth_refusal_that_needs_a_human() {
        let outcome = classify(&response(
            401,
            Vec::new(),
            r#"{"error":{"message":"Invalid OAuth access token","type":"OAuthException","code":190,"error_subcode":463}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::AuthRejected { .. }));
        assert!(outcome.needs_human());
        assert!(!outcome.is_transient());
        assert_eq!(outcome.code(), "threads.auth_rejected");
        assert!(outcome.user_message().contains("expired"));
    }

    #[test]
    fn a_429_is_rate_limited_with_the_declared_window() {
        let outcome = classify(&response(
            429,
            vec![("Retry-After", "900")],
            r#"{"error":{"message":"Application request limit reached","code":4}}"#,
        ));
        match outcome {
            ResponseOutcome::RateLimited {
                retry_after_seconds,
                ..
            } => assert_eq!(retry_after_seconds, Some(900)),
            other => panic!("expected a rate limit, got {other:?}"),
        }
    }

    #[test]
    fn throttle_by_numeric_code_only() {
        let outcome = classify(&response(
            400,
            Vec::new(),
            r#"{"error":{"message":"","type":"OAuthException","code":4,"fbtrace_id":"abc"}}"#,
        ));
        assert!(matches!(
            outcome,
            ResponseOutcome::RateLimited {
                retry_after_seconds: None,
                ..
            }
        ));
    }

    #[test]
    fn business_use_case_codes_are_throttles() {
        for code in [
            80000, 80001, 80002, 80003, 80004, 80005, 80006, 80007, 80008, 80014,
        ] {
            let body = format!(
                r#"{{"error":{{"message":"(#{} ) Application request limit reached","code":{code}}}}}"#,
                code
            );
            let outcome = classify(&response(400, Vec::new(), &body));
            assert!(
                matches!(outcome, ResponseOutcome::RateLimited { .. }),
                "code {code} must classify as a throttle, got {outcome:?}"
            );
            assert!(outcome.is_transient());
        }
    }

    #[test]
    fn the_daily_publishing_cap_is_a_throttle() {
        let outcome = classify(&response(
            400,
            Vec::new(),
            r#"{"error":{"message":"(#9) quota exceeded","code":9,"error_subcode":2207042}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::RateLimited { .. }));
    }

    #[test]
    fn a_policy_block_is_a_hard_stop_not_a_throttle() {
        for body in [
            r#"{"error":{"message":"(#368) temporarily blocked","code":368}}"#,
            r#"{"error":{"message":"action blocked","code":4,"error_subcode":2207051}}"#,
        ] {
            let outcome = classify(&response(400, Vec::new(), body));
            assert!(
                matches!(outcome, ResponseOutcome::FeedbackRequired { .. }),
                "{body} must be a hard stop, got {outcome:?}"
            );
            assert!(!outcome.is_transient());
            assert!(outcome.needs_human());
        }
    }

    #[test]
    fn a_missing_permission_names_the_scope() {
        let outcome = classify(&response(
            403,
            Vec::new(),
            r#"{"error":{"message":"(#10) Application does not have permission for this action","code":10,"error_data":{"details":"requires the threads_content_publish permission"}}}"#,
        ));
        match outcome {
            ResponseOutcome::AuthRejected {
                missing_permission, ..
            } => assert_eq!(
                missing_permission.as_deref(),
                Some("threads_content_publish")
            ),
            other => panic!("expected an auth refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_5xx_is_a_server_error() {
        let outcome = classify(&response(503, Vec::new(), "upstream unavailable"));
        assert!(matches!(
            outcome,
            ResponseOutcome::ServerError { status: 503, .. }
        ));
        assert!(outcome.is_transient());
    }

    #[test]
    fn a_2xx_that_is_not_json_is_malformed_not_success() {
        let outcome = classify(&response(200, Vec::new(), "<xml>nope</xml>"));
        assert!(matches!(outcome, ResponseOutcome::MalformedBody { .. }));
    }

    #[test]
    fn an_empty_2xx_body_is_not_a_success() {
        for status in [200_u16, 201, 204] {
            let outcome = classify(&response(status, Vec::new(), ""));
            assert!(
                matches!(outcome, ResponseOutcome::MalformedBody { .. }),
                "HTTP {status} with no body must not classify as success"
            );
        }
    }

    #[test]
    fn retry_after_can_come_from_the_body() {
        assert_eq!(parse_retry_after_text("retry-after: 15"), Some(15));
        assert_eq!(parse_retry_after_text("no hint here"), None);
    }

    #[test]
    fn the_retryable_set_is_exactly_the_transient_one() {
        assert!(ResponseOutcome::ServerError {
            status: 503,
            detail: String::new()
        }
        .is_transient());
        assert!(!ResponseOutcome::NotFound {
            detail: String::new()
        }
        .is_transient());
        assert!(!ResponseOutcome::AuthRejected {
            detail: String::new(),
            subcode: None,
            missing_permission: None
        }
        .is_transient());
    }
}
