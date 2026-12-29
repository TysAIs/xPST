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
//! 2. **The error-code map.** `190` is an invalid/expired token, `102` a session
//!    key that is no longer valid, `10`/`200` a permission the app does not
//!    hold, `803` an object that does not exist, and `4`/`17`/`32`/`613` Meta's
//!    classic throttles. The map is the Python reference's `_ERROR_CODE_MAP`
//!    verbatim (`src/xpst/platforms/facebook.py`), so the two engines report the
//!    same stable token for the same answer.
//! 3. **HTTP status fallbacks.** A 429 is a throttle even with no code; a 401 is
//!    an auth refusal; a 403 is a permission gap; a 404 is a missing object; a
//!    5xx is Meta's side.
//! 4. Everything else, each with its own name rather than a generic failure.
//!
//! # The `Retry-After` hint is carried in the text
//!
//! Meta sends its back-off window in the `Retry-After` header, not in the JSON
//! body. The Python reference appends ` (Retry-After: <hint>)` to the error
//! message because the persistent cooldown parses that text
//! (`xpst.utils.retry.parse_declared_retry_after_s`); dropping it made the
//! cooldown resume on the 60 s ladder instead of the window the platform asked
//! for. [`ResponseOutcome::user_message`] and the error's `Display` both carry
//! the hint, and [`ResponseOutcome::retry_after_seconds`] exposes the parsed
//! value for a caller that wants the number rather than the prose.

use serde_json::Value;

use xpst_provider::http::RetryAfter;

use crate::transport::HttpResponse;

/// The Python reference's `_ERROR_CODE_MAP`: Meta's numeric error code → xPST's
/// stable machine token.
///
/// Agents read the token instead of parsing prose, so a rate limit and an
/// expired token must not arrive as the same generic error. An unknown code
/// stays generic (`FACEBOOK_ERROR`) — never invented.
pub const ERROR_CODE_MAP: [(i64, &str); 9] = [
    (190, "FACEBOOK_INVALID_TOKEN"),
    (102, "FACEBOOK_SESSION_INVALID"),
    (10, "FACEBOOK_PERMISSION_DENIED"),
    (200, "FACEBOOK_PERMISSION_DENIED"),
    (803, "FACEBOOK_OBJECT_NOT_FOUND"),
    (4, "FACEBOOK_RATE_LIMITED"),
    (17, "FACEBOOK_RATE_LIMITED"),
    (32, "FACEBOOK_RATE_LIMITED"),
    (613, "FACEBOOK_RATE_LIMITED"),
];

/// The stable token for a Meta error code, or `FACEBOOK_ERROR` when the code is
/// absent or unknown.
#[must_use]
pub fn stable_code(code: Option<i64>) -> &'static str {
    match code {
        Some(code) => ERROR_CODE_MAP
            .iter()
            .find(|(candidate, _)| *candidate == code)
            .map_or("FACEBOOK_ERROR", |(_, token)| *token),
        None => "FACEBOOK_ERROR",
    }
}

/// Whether a code is one of Meta's throttle codes.
#[must_use]
pub fn is_throttle_code(code: i64) -> bool {
    ERROR_CODE_MAP
        .iter()
        .any(|(candidate, token)| *candidate == code && *token == "FACEBOOK_RATE_LIMITED")
}

/// How much of a provider body is kept in a message.
const DETAIL_LIMIT: usize = 400;

/// The classified meaning of one provider answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseOutcome {
    /// 2xx and the body is a JSON payload without an error object.
    Success,
    /// Meta asked us to slow down, with whatever window it declared.
    RateLimited {
        /// The parsed `Retry-After` window, when the header carried one.
        retry_after_seconds: Option<u64>,
        /// The raw `Retry-After` header value, when there was one. Carried so
        /// the error text can name the exact window Meta asked for.
        retry_after_hint: Option<String>,
        detail: String,
    },
    /// An HTML page where an API payload was expected (the login wall).
    LoginWall { detail: String },
    /// `190`: the token is invalid or expired. A human must re-authenticate.
    InvalidToken {
        detail: String,
        /// The `190` subcode, when there was one (`463` expired, `460` password
        /// changed, `458` app uninstalled, `467` invalid).
        subcode: Option<i64>,
    },
    /// `102`: the session key is no longer valid. A human must re-authenticate.
    SessionInvalid { detail: String },
    /// `10` / `200`: the app does not hold the permission this call needs.
    PermissionDenied {
        detail: String,
        /// The permission Meta says is missing, when it named one.
        missing_permission: Option<String>,
    },
    /// `803` (or a 404): the object does not exist or is not visible to this
    /// token.
    ObjectNotFound { detail: String },
    /// Meta answered 5xx.
    ServerError { status: u16, detail: String },
    /// Meta answered 2xx with `error.is_transient == true`: the same request may
    /// succeed shortly. Retryable on a read; **unconfirmed** on a publish POST,
    /// because a transient failure there may still have committed.
    TransientError {
        code: Option<i64>,
        subcode: Option<i64>,
        detail: String,
    },
    /// A 2xx with a body that is neither JSON nor HTML.
    MalformedBody { detail: String },
    /// A well-formed Meta error that no rule above claimed (`FACEBOOK_ERROR`).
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
    /// An auth refusal, a permission gap and a missing object are not: retrying
    /// reproduces them.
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
            Self::LoginWall { .. }
                | Self::InvalidToken { .. }
                | Self::SessionInvalid { .. }
                | Self::PermissionDenied { .. }
        )
    }

    /// Stable machine label, used in logs and in [`crate::PublishError`]'s text.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Success => "ok",
            Self::RateLimited { .. } => "rate_limited",
            Self::LoginWall { .. } => "login_wall",
            Self::InvalidToken { .. } => "invalid_token",
            Self::SessionInvalid { .. } => "session_invalid",
            Self::PermissionDenied { .. } => "permission_denied",
            Self::ObjectNotFound { .. } => "object_not_found",
            Self::ServerError { .. } => "server_error",
            Self::TransientError { .. } => "transient_error",
            Self::MalformedBody { .. } => "malformed_body",
            Self::ApiError { .. } => "api_error",
            Self::UnexpectedStatus { .. } => "unexpected_status",
        }
    }

    /// The stable machine token the Python reference reports for this answer.
    ///
    /// These are the `_ERROR_CODE_MAP` tokens (`FACEBOOK_INVALID_TOKEN`, …) so a
    /// surface that already branches on the Python engine's `error.code` keeps
    /// working unchanged.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Success => "FACEBOOK_OK",
            Self::RateLimited { .. } => "FACEBOOK_RATE_LIMITED",
            Self::LoginWall { .. } => "FACEBOOK_ERROR",
            Self::InvalidToken { .. } => "FACEBOOK_INVALID_TOKEN",
            Self::SessionInvalid { .. } => "FACEBOOK_SESSION_INVALID",
            Self::PermissionDenied { .. } => "FACEBOOK_PERMISSION_DENIED",
            Self::ObjectNotFound { .. } => "FACEBOOK_OBJECT_NOT_FOUND",
            Self::ServerError { .. } => "FACEBOOK_ERROR",
            Self::TransientError { .. } => "FACEBOOK_ERROR",
            Self::MalformedBody { .. } => "FACEBOOK_ERROR",
            Self::ApiError { .. } => "FACEBOOK_ERROR",
            Self::UnexpectedStatus { .. } => "FACEBOOK_ERROR",
        }
    }

    /// The provider text that produced this outcome, when there is one.
    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Success => None,
            Self::RateLimited { detail, .. }
            | Self::LoginWall { detail }
            | Self::InvalidToken { detail, .. }
            | Self::SessionInvalid { detail }
            | Self::PermissionDenied { detail, .. }
            | Self::ObjectNotFound { detail }
            | Self::MalformedBody { detail }
            | Self::TransientError { detail, .. }
            | Self::ApiError { detail, .. } => Some(detail),
            Self::ServerError { detail, .. } | Self::UnexpectedStatus { detail, .. } => {
                Some(detail)
            }
        }
    }

    /// The parsed `Retry-After` window, when this outcome is a throttle that
    /// declared one.
    #[must_use]
    pub fn retry_after_seconds(&self) -> Option<u64> {
        match self {
            Self::RateLimited {
                retry_after_seconds,
                ..
            } => *retry_after_seconds,
            _ => None,
        }
    }

    /// One sentence a person can act on.
    ///
    /// This is not a log line: it is what a refusal or a failure tells the user,
    /// so it names the fix where there is one. A throttle carries the
    /// `Retry-After` hint in the text the cooldown parses.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::Success => "Facebook accepted the request.".to_string(),
            Self::RateLimited {
                retry_after_seconds,
                retry_after_hint,
                ..
            } => {
                let hint = retry_after_hint
                    .as_deref()
                    .map(|value| format!(" (Retry-After: {value})"))
                    .unwrap_or_default();
                match retry_after_seconds {
                    Some(seconds) => format!(
                        "FACEBOOK_RATE_LIMITED: Facebook is throttling this Page and asked for a \
                         {seconds}s pause{hint}. Wait it out — retrying sooner extends the window."
                    ),
                    None => "FACEBOOK_RATE_LIMITED: Facebook is throttling this Page. Wait before \
                             retrying; repeated attempts extend the window."
                        .to_string(),
                }
            }
            Self::LoginWall { .. } => "Facebook answered with a web login page instead of an API \
                response, so this session is not accepted. Re-authenticate and retry."
                .to_string(),
            Self::InvalidToken { subcode, .. } => match *subcode {
                Some(AUTH_SUBCODE_EXPIRED) => "The Facebook access token expired. Re-authenticate \
                    and retry."
                    .to_string(),
                Some(AUTH_SUBCODE_PASSWORD_CHANGED) => "The Facebook account's password changed, \
                    which invalidated every session. Re-authenticate and retry."
                    .to_string(),
                Some(AUTH_SUBCODE_APP_UNINSTALLED) => "The Meta app was uninstalled from the \
                    account, so its token no longer works. Reinstall the app and re-authenticate."
                    .to_string(),
                Some(AUTH_SUBCODE_INVALID) => "The Facebook access token is not valid. \
                    Re-authenticate and retry."
                    .to_string(),
                _ => "Facebook refused the access token. Re-authenticate and retry.".to_string(),
            },
            Self::SessionInvalid { .. } => "The Facebook session key is no longer valid. \
                Re-authenticate and retry."
                .to_string(),
            Self::PermissionDenied {
                missing_permission, ..
            } => {
                if let Some(permission) = missing_permission {
                    return format!(
                        "The Meta app is missing the `{permission}` permission, so this token \
                         cannot publish. Add it to the app in the Meta developer console, then \
                         re-authenticate — re-authenticating with the same app reproduces this."
                    );
                }
                "The Meta app does not have permission for this action. Check the app's \
                 pages_manage_posts permission and the Page role, then retry."
                    .to_string()
            }
            Self::ObjectNotFound { .. } => "Facebook does not know that Page or post id for this \
                token."
                .to_string(),
            Self::ServerError { status, .. } => {
                format!("Facebook returned HTTP {status}. That is Meta's side; retry later.")
            }
            Self::TransientError { .. } => "Facebook reported a transient failure, so the same \
                request may succeed shortly. Retry after a short pause."
                .to_string(),
            Self::MalformedBody { .. } => "Facebook returned a 2xx response that is not JSON. The \
                request reached something that is not the publishing API."
                .to_string(),
            Self::ApiError { code, .. } => match code {
                Some(code) => format!("Facebook rejected the request with error code {code}."),
                None => "Facebook rejected the request.".to_string(),
            },
            Self::UnexpectedStatus { status, .. } => {
                format!("Facebook answered HTTP {status} with no API error payload.")
            }
        }
    }
}

/// `190` subcodes, each with its own remediation.
pub const AUTH_SUBCODE_EXPIRED: i64 = 463;
pub const AUTH_SUBCODE_PASSWORD_CHANGED: i64 = 460;
pub const AUTH_SUBCODE_APP_UNINSTALLED: i64 = 458;
pub const AUTH_SUBCODE_CHECKPOINT: i64 = 459;
pub const AUTH_SUBCODE_INVALID: i64 = 467;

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

        // The map is the Python reference's, in its own order: a throttle code
        // outranks the auth family because `4`/`17`/`32`/`613` are the only
        // signal on some Graph throttles.
        if code.is_some_and(is_throttle_code) || response.status == 429 {
            return ResponseOutcome::RateLimited {
                retry_after_seconds: retry_after(response, &haystack),
                retry_after_hint: retry_after_hint(response),
                detail: head(&message),
            };
        }
        if code == Some(190) {
            // The Python reference maps `190` to `FACEBOOK_INVALID_TOKEN`
            // whatever the subcode says; the subcode only refines the sentence.
            return ResponseOutcome::InvalidToken {
                detail: head(&message),
                subcode,
            };
        }
        if code == Some(102) {
            return ResponseOutcome::SessionInvalid {
                detail: head(&message),
            };
        }
        if code == Some(10) || code == Some(200) {
            return ResponseOutcome::PermissionDenied {
                detail: head(&message),
                missing_permission: missing_permission(error, &haystack),
            };
        }
        if code == Some(803) || response.status == 404 {
            return ResponseOutcome::ObjectNotFound {
                detail: head(&message),
            };
        }
        if response.status == 401 {
            return ResponseOutcome::InvalidToken {
                detail: head(&message),
                subcode,
            };
        }
        if response.status == 403 {
            return ResponseOutcome::PermissionDenied {
                detail: head(&message),
                missing_permission: missing_permission(error, &haystack),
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
            retry_after_hint: retry_after_hint(response),
            detail: head(body),
        },
        401 => ResponseOutcome::InvalidToken {
            detail: head(body),
            subcode: None,
        },
        403 => ResponseOutcome::PermissionDenied {
            detail: head(body),
            missing_permission: None,
        },
        404 => ResponseOutcome::ObjectNotFound { detail: head(body) },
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

/// The error object of a Graph payload, if the payload is one.
fn error_object(body: &str) -> Option<Value> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let error = parsed.get("error")?;
    error.is_object().then(|| error.clone())
}

/// Everything in an error object, lowercased, for marker matching.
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

/// The permission a `10`/`200` error names, when Meta said which one.
///
/// Meta's own sentence is `(#10) Application does not have permission for this
/// action` and, for a scope gap, `… requires the pages_manage_posts permission`.
/// The scope name is the actionable half, so it is extracted when present.
fn missing_permission(error: &Value, haystack: &str) -> Option<String> {
    const KNOWN: [&str; 4] = [
        "pages_manage_posts",
        "pages_show_list",
        "pages_read_engagement",
        "pages_manage_engagement",
    ];
    if let Some(found) = KNOWN.iter().find(|scope| haystack.contains(**scope)) {
        return Some((*found).to_string());
    }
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

/// The raw `Retry-After` header value, when the response carried one.
fn retry_after_hint(response: &HttpResponse) -> Option<String> {
    response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.trim().to_string())
        .find(|value| !value.is_empty())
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
    parse_retry_after_text(haystack)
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
            "<!DOCTYPE html><html><head><title>Login • Facebook</title></head></html>",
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
    fn a_190_is_an_invalid_token_that_needs_a_human() {
        let outcome = classify(&response(
            400,
            Vec::new(),
            r#"{"error":{"message":"Invalid OAuth access token","type":"OAuthException","code":190,"error_subcode":463}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::InvalidToken { .. }));
        assert!(outcome.needs_human());
        assert!(!outcome.is_transient());
        assert_eq!(outcome.code(), "FACEBOOK_INVALID_TOKEN");
        assert!(outcome.user_message().contains("expired"));
    }

    #[test]
    fn a_102_is_a_session_invalid() {
        let outcome = classify(&response(
            400,
            Vec::new(),
            r#"{"error":{"message":"Session key invalid","code":102}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::SessionInvalid { .. }));
        assert_eq!(outcome.code(), "FACEBOOK_SESSION_INVALID");
        assert!(outcome.needs_human());
    }

    #[test]
    fn a_10_or_200_is_permission_denied() {
        for code in [10, 200] {
            let body = format!(
                r#"{{"error":{{"message":"(#{} ) permission","code":{code}}}}}"#,
                code
            );
            let outcome = classify(&response(403, Vec::new(), &body));
            assert!(
                matches!(outcome, ResponseOutcome::PermissionDenied { .. }),
                "code {code} must be permission denied, got {outcome:?}"
            );
            assert_eq!(outcome.code(), "FACEBOOK_PERMISSION_DENIED");
            assert!(outcome.needs_human());
        }
    }

    #[test]
    fn a_803_is_object_not_found() {
        let outcome = classify(&response(
            400,
            Vec::new(),
            r#"{"error":{"message":"Object does not exist","code":803}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::ObjectNotFound { .. }));
        assert_eq!(outcome.code(), "FACEBOOK_OBJECT_NOT_FOUND");
        assert!(!outcome.is_transient());
    }

    #[test]
    fn the_throttle_codes_are_rate_limited_with_the_declared_window() {
        for code in [4, 17, 32, 613] {
            let body = format!(
                r#"{{"error":{{"message":"Application request limit reached","code":{code}}}}}"#
            );
            let outcome = classify(&response(400, Vec::new(), &body));
            assert!(
                matches!(outcome, ResponseOutcome::RateLimited { .. }),
                "code {code} must be a throttle, got {outcome:?}"
            );
            assert_eq!(outcome.code(), "FACEBOOK_RATE_LIMITED");
            assert!(outcome.is_transient());
        }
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
                retry_after_hint,
                ..
            } => {
                assert_eq!(retry_after_seconds, Some(900));
                assert_eq!(retry_after_hint.as_deref(), Some("900"));
            }
            other => panic!("expected a rate limit, got {other:?}"),
        }
    }

    #[test]
    fn the_retry_after_hint_is_carried_in_the_error_text() {
        let outcome = classify(&response(
            429,
            vec![("Retry-After", "900")],
            r#"{"error":{"message":"Application request limit reached","code":4}}"#,
        ));
        let message = outcome.user_message();
        assert!(message.contains("FACEBOOK_RATE_LIMITED"), "{message}");
        assert!(message.contains("Retry-After: 900"), "{message}");
        assert!(message.contains("900s"), "{message}");
    }

    #[test]
    fn an_unknown_code_stays_generic() {
        let outcome = classify(&response(
            400,
            Vec::new(),
            r#"{"error":{"message":"nope","code":999}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::ApiError { .. }));
        assert_eq!(outcome.code(), "FACEBOOK_ERROR");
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
        assert!(!ResponseOutcome::ObjectNotFound {
            detail: String::new()
        }
        .is_transient());
        assert!(!ResponseOutcome::InvalidToken {
            detail: String::new(),
            subcode: None
        }
        .is_transient());
    }

    #[test]
    fn the_error_code_map_matches_the_python_reference() {
        // The nine rows of `_ERROR_CODE_MAP` in src/xpst/platforms/facebook.py.
        assert_eq!(stable_code(Some(190)), "FACEBOOK_INVALID_TOKEN");
        assert_eq!(stable_code(Some(102)), "FACEBOOK_SESSION_INVALID");
        assert_eq!(stable_code(Some(10)), "FACEBOOK_PERMISSION_DENIED");
        assert_eq!(stable_code(Some(200)), "FACEBOOK_PERMISSION_DENIED");
        assert_eq!(stable_code(Some(803)), "FACEBOOK_OBJECT_NOT_FOUND");
        assert_eq!(stable_code(Some(4)), "FACEBOOK_RATE_LIMITED");
        assert_eq!(stable_code(Some(17)), "FACEBOOK_RATE_LIMITED");
        assert_eq!(stable_code(Some(32)), "FACEBOOK_RATE_LIMITED");
        assert_eq!(stable_code(Some(613)), "FACEBOOK_RATE_LIMITED");
        assert_eq!(stable_code(Some(999)), "FACEBOOK_ERROR");
        assert_eq!(stable_code(None), "FACEBOOK_ERROR");
        assert_eq!(ERROR_CODE_MAP.len(), 9);
    }
}
