//! What TikTok's answer actually means.
//!
//! Every failure this crate reports is one of the outcomes below. That is the
//! point: "the request failed" is not an error message a person or an agent can
//! act on, and TikTok's Content Posting API reports most failures inside a
//! **200** response as `{"error": {"code": "…", "message": "…", "log_id": "…"}}`
//! — a body that parses as JSON and is not a success.
//!
//! The classification order matters and is deliberate:
//!
//! 1. **The error envelope.** `error.code` is `"ok"` on success and a stable
//!    machine token otherwise. A non-`ok` code is classified by the code first
//!    (`access_token_invalid` → auth, `rate_limit_exceeded` → throttle, the
//!    unaudited-client markers → [`ResponseOutcome::UnauditedClient`], …) and
//!    by the HTTP status second.
//! 2. **HTTP status fallbacks.** A 401 is an auth refusal, a 429 a throttle, a
//!    403 a permission gap, a 404 a missing object, a 5xx TikTok's side.
//! 3. **A 2xx without an error envelope** is a success only when the body is a
//!    JSON object; anything else is [`ResponseOutcome::MalformedBody`].
//!
//! # The `Retry-After` hint is carried in the text
//!
//! TikTok sends its back-off window in the `Retry-After` header, and sometimes
//! only inside the JSON error envelope's message. The Python reference appends
//! ` (Retry-After: <hint>)` to the error message because the persistent cooldown
//! parses that text (`xpst.utils.retry.parse_declared_retry_after_s`); dropping
//! it made a 900 s ask run at the 60 s escalation floor. Only a numeric value is
//! carried: the cooldown parser reads digits, so the HTTP-date header form would
//! be misread. [`ResponseOutcome::user_message`] and the error's `Display` both
//! carry the hint, and [`ResponseOutcome::retry_after_seconds`] exposes the
//! parsed value for a caller that wants the number rather than the prose.

use serde_json::Value;

use crate::transport::HttpResponse;

/// The unaudited-client markers the Python reference recognises
/// (`TikTokUploader._unaudited_client_refused`).
///
/// TikTok refuses a public Direct Post from an unaudited client with one of
/// these codes; the legitimate no-audit path is the inbox draft, which the
/// caller chooses — this crate never downgrades a post on its own.
pub const UNAUDITED_MARKERS: [&str; 3] = [
    "unaudited_client_can_only_post_to_private_accounts",
    "audience_restricted_by_client_auth",
    "privacy_level_not_authorized",
];

/// The scope marker: the token does not carry `video.publish` / `video.upload`.
pub const SCOPE_NOT_AUTHORIZED: &str = "scope_not_authorized";

/// How much of a provider body is kept in a message.
const DETAIL_LIMIT: usize = 400;

/// The classified meaning of one provider answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseOutcome {
    /// 2xx and the body is a JSON object whose `error.code` is `ok` or absent.
    Success,
    /// TikTok asked us to slow down, with whatever window it declared.
    RateLimited {
        /// The parsed `Retry-After` window, when the header or the body carried
        /// one.
        retry_after_seconds: Option<u64>,
        /// The raw hint value, when there was one. Carried so the error text
        /// can name the exact window TikTok asked for.
        retry_after_hint: Option<String>,
        detail: String,
    },
    /// 401 or `access_token_invalid`: the token is invalid or expired. A human
    /// must re-authenticate.
    AuthExpired { detail: String },
    /// The token does not carry the scope this call needs
    /// (`scope_not_authorized`), or a 403 with no more specific code.
    PermissionDenied { detail: String },
    /// The client is not audited for public Direct Post
    /// (`unaudited_client_can_only_post_to_private_accounts`, …).
    ///
    /// A human must either get the app audited or use the inbox-draft route;
    /// retrying reproduces it.
    UnauditedClient { detail: String },
    /// TikTok blocked the request for policy or spam reasons (`spam_risk_*`,
    /// `risk_*`). Retrying deepens it.
    PolicyBlocked { detail: String },
    /// The publish id or object does not exist (404, `invalid_publish_id`).
    NotFound { detail: String },
    /// TikTok answered 5xx or `internal_error` / `server_error`.
    ServerError { status: u16, detail: String },
    /// A 2xx with a body that is not a JSON object.
    MalformedBody { detail: String },
    /// A well-formed TikTok error that no rule above claimed.
    ApiError {
        code: Option<String>,
        detail: String,
    },
    /// A non-2xx answer with no JSON error envelope.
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
    /// `RateLimited` and `ServerError` are the retryable set. An auth refusal,
    /// a permission gap, an unaudited-client refusal and a policy block are
    /// not: retrying reproduces them.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::RateLimited { .. } | Self::ServerError { .. })
    }

    /// Whether a human must act before any retry can succeed.
    #[must_use]
    pub fn needs_human(&self) -> bool {
        matches!(
            self,
            Self::AuthExpired { .. }
                | Self::PermissionDenied { .. }
                | Self::UnauditedClient { .. }
                | Self::PolicyBlocked { .. }
        )
    }

    /// Stable machine label, used in logs and in [`crate::PublishError`]'s text.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Success => "ok",
            Self::RateLimited { .. } => "rate_limited",
            Self::AuthExpired { .. } => "auth_expired",
            Self::PermissionDenied { .. } => "permission_denied",
            Self::UnauditedClient { .. } => "unaudited_client",
            Self::PolicyBlocked { .. } => "policy_blocked",
            Self::NotFound { .. } => "not_found",
            Self::ServerError { .. } => "server_error",
            Self::MalformedBody { .. } => "malformed_body",
            Self::ApiError { .. } => "api_error",
            Self::UnexpectedStatus { .. } => "unexpected_status",
        }
    }

    /// The stable machine token the Python reference reports for this answer.
    ///
    /// `TIKTOK_AUTH_EXPIRED` and `TIKTOK_RATE_LIMITED` are the Python tokens
    /// verbatim. The Python connector collapses every other non-2xx answer into
    /// `TIKTOK_HTTP_ERROR`; this crate names the class instead, which is a
    /// recorded divergence (see the parity test).
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Success => "TIKTOK_OK",
            Self::RateLimited { .. } => "TIKTOK_RATE_LIMITED",
            Self::AuthExpired { .. } => "TIKTOK_AUTH_EXPIRED",
            Self::PermissionDenied { .. } => "TIKTOK_PERMISSION_DENIED",
            Self::UnauditedClient { .. } => "TIKTOK_UNAUDITED_CLIENT",
            Self::PolicyBlocked { .. } => "TIKTOK_POLICY_BLOCKED",
            Self::NotFound { .. } => "TIKTOK_NOT_FOUND",
            Self::ServerError { .. } => "TIKTOK_SERVER_ERROR",
            Self::MalformedBody { .. } => "TIKTOK_MALFORMED_BODY",
            Self::ApiError { .. } => "TIKTOK_API_ERROR",
            Self::UnexpectedStatus { .. } => "TIKTOK_HTTP_ERROR",
        }
    }

    /// The provider text that produced this outcome, when there is one.
    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Success => None,
            Self::RateLimited { detail, .. }
            | Self::AuthExpired { detail }
            | Self::PermissionDenied { detail }
            | Self::UnauditedClient { detail }
            | Self::PolicyBlocked { detail }
            | Self::NotFound { detail }
            | Self::MalformedBody { detail }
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
            Self::Success => "TikTok accepted the request.".to_string(),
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
                        "TIKTOK_RATE_LIMITED: Rate limit exceeded (6 req/min). Try again later. \
                         TikTok asked for a {seconds}s pause{hint}."
                    ),
                    None => {
                        "TIKTOK_RATE_LIMITED: Rate limit exceeded (6 req/min). Try again later."
                            .to_string()
                    }
                }
            }
            Self::AuthExpired { .. } => "TIKTOK_AUTH_EXPIRED: Access token expired or invalid. \
                Re-authenticate with `xpst auth tiktok` and retry."
                .to_string(),
            Self::PermissionDenied { .. } => "TIKTOK_PERMISSION_DENIED: the access token does not \
                carry the scope this call needs (video.publish for Direct Post, video.upload for \
                inbox drafts). Re-authorise the app with the scope and retry."
                .to_string(),
            Self::UnauditedClient { .. } => "TIKTOK_UNAUDITED_CLIENT: TikTok refused a public \
                Direct Post because this app is not audited. Get the app audited, or upload as \
                an inbox draft (draft_mode) and finish the post in the TikTok app."
                .to_string(),
            Self::PolicyBlocked { .. } => "TIKTOK_POLICY_BLOCKED: TikTok blocked this post for \
                policy or spam reasons. Retrying deepens the block — review the account and the \
                content before trying again."
                .to_string(),
            Self::NotFound { .. } => "TikTok does not know that publish id or object for this \
                token."
                .to_string(),
            Self::ServerError { status, .. } => {
                format!("TikTok returned HTTP {status}. That is TikTok's side; retry later.")
            }
            Self::MalformedBody { .. } => "TikTok returned a 2xx response that is not a JSON \
                object. The request reached something that is not the Content Posting API."
                .to_string(),
            Self::ApiError { code, .. } => match code {
                Some(code) => format!("TikTok rejected the request with error code {code}."),
                None => "TikTok rejected the request.".to_string(),
            },
            Self::UnexpectedStatus { status, .. } => {
                format!("TikTok answered HTTP {status} with no API error payload.")
            }
        }
    }
}

/// Classify one provider answer.
#[must_use]
pub fn classify(response: &HttpResponse) -> ResponseOutcome {
    let body = response.body.as_str();
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let error = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_object);

    if let Some(error) = error {
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let detail = head(&message);
        let code_ref = code.as_deref().unwrap_or_default();
        let lowered = code_ref.to_ascii_lowercase();

        if lowered == "ok" {
            return if response.is_success() {
                ResponseOutcome::Success
            } else {
                ResponseOutcome::UnexpectedStatus {
                    status: response.status,
                    detail: head(body),
                }
            };
        }

        // A throttle is a throttle whatever the status says.
        if response.status == 429
            || lowered.contains("rate_limit")
            || lowered.contains("too_many_request")
        {
            let (seconds, hint) = declared_retry_after(response, body);
            return ResponseOutcome::RateLimited {
                retry_after_seconds: seconds,
                retry_after_hint: hint,
                detail,
            };
        }
        if response.status == 401
            || lowered.contains("access_token_invalid")
            || lowered.contains("access_token_expired")
            || lowered.contains("token_expired")
        {
            return ResponseOutcome::AuthExpired { detail };
        }
        if UNAUDITED_MARKERS.iter().any(|marker| lowered == *marker) {
            return ResponseOutcome::UnauditedClient { detail };
        }
        if lowered == SCOPE_NOT_AUTHORIZED {
            return ResponseOutcome::PermissionDenied { detail };
        }
        if lowered.starts_with("spam_risk") || lowered.starts_with("risk_") {
            return ResponseOutcome::PolicyBlocked { detail };
        }
        if lowered == "invalid_publish_id" || response.status == 404 {
            return ResponseOutcome::NotFound { detail };
        }
        if (500..600).contains(&response.status)
            || lowered == "internal_error"
            || lowered == "server_error"
        {
            return ResponseOutcome::ServerError {
                status: response.status,
                detail,
            };
        }
        if response.status == 403 {
            return ResponseOutcome::PermissionDenied { detail };
        }
        return ResponseOutcome::ApiError { code, detail };
    }

    if response.is_success() {
        return match parsed {
            Some(Value::Object(_)) => ResponseOutcome::Success,
            _ => ResponseOutcome::MalformedBody { detail: head(body) },
        };
    }

    match response.status {
        429 => {
            let (seconds, hint) = declared_retry_after(response, body);
            ResponseOutcome::RateLimited {
                retry_after_seconds: seconds,
                retry_after_hint: hint,
                detail: head(body),
            }
        }
        401 => ResponseOutcome::AuthExpired { detail: head(body) },
        403 => ResponseOutcome::PermissionDenied { detail: head(body) },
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

/// The declared pause, from the header first and the body second.
///
/// Mirrors `TikTokUploader._declared_retry_after`: the `Retry-After` header is
/// used only when it is a bare integer (`str.isdigit()`), and otherwise the
/// body is searched for a `retry-after` / `retry_after` / `retry after` hint
/// with up to six digits. Only a numeric value is carried: the cooldown parser
/// reads digits, so the HTTP-date header form would be misread.
fn declared_retry_after(response: &HttpResponse, body: &str) -> (Option<u64>, Option<String>) {
    if let Some(header) = response.header("retry-after") {
        let trimmed = header.trim();
        if !trimmed.is_empty() && trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
            if let Ok(seconds) = trimmed.parse::<u64>() {
                return (Some(seconds), Some(trimmed.to_string()));
            }
        }
    }
    match parse_retry_after_text(body) {
        Some(seconds) => (Some(seconds), Some(seconds.to_string())),
        None => (None, None),
    }
}

/// `retry-after: 900` / `retry_after=120` / `retry after 60` inside a body.
///
/// The Python regex is `retry[-_ ]after\D{0,3}(\d{1,6})`, case-insensitive.
#[must_use]
pub fn parse_retry_after_text(text: &str) -> Option<u64> {
    let lowered = text.to_ascii_lowercase();
    let bytes = lowered.as_bytes();
    let mut index = 0usize;
    while index + 5 <= bytes.len() {
        let rest = &lowered[index..];
        let marker = if rest.starts_with("retry-after") {
            Some("retry-after".len())
        } else if rest.starts_with("retry_after") {
            Some("retry_after".len())
        } else if rest.starts_with("retry after") {
            Some("retry after".len())
        } else {
            None
        };
        if let Some(length) = marker {
            let after = &rest[length..];
            let mut chars = after.chars();
            let mut skipped = 0usize;
            let mut digits = String::new();
            while skipped < 3 {
                match chars.clone().next() {
                    Some(ch) if !ch.is_ascii_digit() => {
                        chars.next();
                        skipped += 1;
                    }
                    _ => break,
                }
            }
            for ch in chars.by_ref() {
                if ch.is_ascii_digit() && digits.len() < 6 {
                    digits.push(ch);
                } else {
                    break;
                }
            }
            if !digits.is_empty() {
                return digits.parse().ok();
            }
        }
        index += 1;
    }
    None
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
    fn an_ok_envelope_on_200_is_success() {
        let outcome = classify(&response(
            200,
            Vec::new(),
            r#"{"data":{"publish_id":"v_pub_file_1"},"error":{"code":"ok","message":"","log_id":"1"}}"#,
        ));
        assert_eq!(outcome, ResponseOutcome::Success);
        assert_eq!(outcome.code(), "TIKTOK_OK");
    }

    #[test]
    fn a_200_with_a_non_ok_envelope_is_not_success() {
        let outcome = classify(&response(
            200,
            Vec::new(),
            r#"{"data":{},"error":{"code":"spam_risk_too_many_posts","message":"Too many posts.","log_id":"1"}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::PolicyBlocked { .. }));
        assert_eq!(outcome.code(), "TIKTOK_POLICY_BLOCKED");
        assert!(!outcome.is_transient());
        assert!(outcome.needs_human());
    }

    #[test]
    fn a_401_is_an_auth_expiry_that_needs_a_human() {
        let outcome = classify(&response(
            401,
            Vec::new(),
            r#"{"error":{"code":"access_token_invalid","message":"The access_token is invalid or has expired.","log_id":"1"}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::AuthExpired { .. }));
        assert!(outcome.needs_human());
        assert!(!outcome.is_transient());
        assert_eq!(outcome.code(), "TIKTOK_AUTH_EXPIRED");
    }

    #[test]
    fn the_unaudited_markers_are_their_own_outcome() {
        for marker in UNAUDITED_MARKERS {
            let body =
                format!(r#"{{"error":{{"code":"{marker}","message":"nope","log_id":"1"}}}}"#);
            let outcome = classify(&response(403, Vec::new(), &body));
            assert!(
                matches!(outcome, ResponseOutcome::UnauditedClient { .. }),
                "{marker} must be an unaudited-client refusal, got {outcome:?}"
            );
            assert_eq!(outcome.code(), "TIKTOK_UNAUDITED_CLIENT");
            assert!(outcome.needs_human());
        }
    }

    #[test]
    fn scope_not_authorized_is_a_permission_gap() {
        let outcome = classify(&response(
            401,
            Vec::new(),
            r#"{"error":{"code":"scope_not_authorized","message":"The access token does not carry the scope.","log_id":"1"}}"#,
        ));
        // A 401 is an auth expiry whatever the code says: the token must be
        // re-issued either way.
        assert!(matches!(outcome, ResponseOutcome::AuthExpired { .. }));

        let outcome = classify(&response(
            403,
            Vec::new(),
            r#"{"error":{"code":"scope_not_authorized","message":"The access token does not carry the scope.","log_id":"1"}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::PermissionDenied { .. }));
        assert_eq!(outcome.code(), "TIKTOK_PERMISSION_DENIED");
    }

    #[test]
    fn a_429_is_rate_limited_with_the_declared_window() {
        let outcome = classify(&response(
            429,
            vec![("Retry-After", "900")],
            r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests.","log_id":"1"}}"#,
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
            r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests.","log_id":"1"}}"#,
        ));
        let message = outcome.user_message();
        assert!(message.contains("TIKTOK_RATE_LIMITED"), "{message}");
        assert!(message.contains("Retry-After: 900"), "{message}");
        assert!(message.contains("900s"), "{message}");
    }

    #[test]
    fn retry_after_can_come_from_the_body_when_the_header_is_not_numeric() {
        let outcome = classify(&response(
            429,
            vec![("Retry-After", "Wed, 21 Oct 2026 07:28:00 GMT")],
            r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests. Retry after 120 seconds.","log_id":"1"}}"#,
        ));
        assert_eq!(outcome.retry_after_seconds(), Some(120));
        assert!(outcome.user_message().contains("Retry-After: 120"));
    }

    #[test]
    fn retry_after_text_parses_the_python_shapes() {
        assert_eq!(parse_retry_after_text("retry-after: 15"), Some(15));
        assert_eq!(parse_retry_after_text("retry_after=120"), Some(120));
        assert_eq!(parse_retry_after_text("Retry after 60 seconds"), Some(60));
        assert_eq!(parse_retry_after_text("no hint here"), None);
        assert_eq!(parse_retry_after_text("retry-after: 1234567"), Some(123456));
    }

    #[test]
    fn an_unknown_code_stays_generic() {
        let outcome = classify(&response(
            400,
            Vec::new(),
            r#"{"error":{"code":"something_new","message":"nope","log_id":"1"}}"#,
        ));
        assert!(matches!(outcome, ResponseOutcome::ApiError { .. }));
        assert_eq!(outcome.code(), "TIKTOK_API_ERROR");
        assert_eq!(outcome.detail(), Some("nope"));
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
        let outcome = classify(&response(200, Vec::new(), "<html>nope</html>"));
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
        assert!(!ResponseOutcome::AuthExpired {
            detail: String::new()
        }
        .is_transient());
    }
}
