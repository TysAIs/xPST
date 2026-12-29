//! Known-id readback: OAuth 1.0a signed GET /2/tweets/{id} (M1.3 chunk C4).
//!
//! 200 with data.id == requested id -> Found; 404, or a body carrying
//! X code 144/34 or the v2 Not Found Error title -> Absent; every other
//! status, transport failure, credential failure, malformed body, or a
//! 200 naming a different id -> Unknown. Nothing here guesses: a failure
//! never settles as Absent. No live call is made by tests.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readback {
    Found,
    Absent,
    Unknown {
        detail: String,
        /// The longest rate-limit window X declared on the response
        /// that produced this `Unknown`, in milliseconds (`C-09`):
        /// `max(Retry-After, reset_at - now)` over
        /// `x-user-limit-24hour-reset`, `x-app-limit-24hour-reset`,
        /// `x-rate-limit-reset` and `Retry-After`. `Some` only when a
        /// 429 (or code `88`) response carried a usable header.
        retry_after_ms: Option<i64>,
    },
}

/// The X error code of a body, when it carries one (errors[0].code or code).
pub(crate) fn body_error_code(body: &[u8]) -> Option<i64> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    value
        .get("errors")
        .and_then(serde_json::Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(|error| error.get("code"))
        .and_then(serde_json::Value::as_i64)
        .or_else(|| value.get("code").and_then(serde_json::Value::as_i64))
}

/// Whether a body carries the v2 Not Found Error title (errors[0].title
/// or the top-level title).
pub(crate) fn body_says_not_found(body: &[u8]) -> bool {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
        let in_errors = value
            .get("errors")
            .and_then(serde_json::Value::as_array)
            .and_then(|errors| errors.first())
            .and_then(|error| error.get("title"))
            .and_then(serde_json::Value::as_str)
            == Some("Not Found Error");
        let top = value.get("title").and_then(serde_json::Value::as_str) == Some("Not Found Error");
        if in_errors || top {
            return true;
        }
    }
    matches!(body_error_code(body), Some(144) | Some(34))
}

/// A tweet id is a decimal snowflake: non-empty, ASCII digits only.
#[must_use]
pub fn is_valid_tweet_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

#[must_use]
pub fn classify_readback(status: u16, body: &[u8], tweet_id: &str) -> Readback {
    if status == 404 || body_says_not_found(body) {
        return Readback::Absent;
    }
    if status != 200 {
        return Readback::Unknown {
            detail: format!("GET /2/tweets/{{id}} answered status {status}"),
            retry_after_ms: None,
        };
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Readback::Unknown {
            detail: "tweet readback body was not valid JSON".to_owned(),
            retry_after_ms: None,
        };
    };
    match value
        .get("data")
        .and_then(|data| data.get("id"))
        .and_then(serde_json::Value::as_str)
    {
        Some(id) if id == tweet_id => Readback::Found,
        Some(id) => Readback::Unknown {
            detail: format!("tweet readback named a different id ({id})"),
            retry_after_ms: None,
        },
        None => Readback::Unknown {
            detail: "tweet readback body had no data.id".to_owned(),
            retry_after_ms: None,
        },
    }
}

/// Classify a whole response, headers included (`C-09`): identical to
/// [`classify_readback`], except a rate-limited answer (HTTP 429, or a
/// body carrying X code `88`) also carries the longest declared window
/// as `retry_after_ms`, parsed from the reset / `Retry-After` headers
/// before they are dropped.
#[must_use]
pub fn classify_readback_response(
    response: &crate::transport::Response,
    tweet_id: &str,
) -> Readback {
    let classified = classify_readback(response.status, &response.body, tweet_id);
    let rate_limited = response.status == 429 || body_error_code(&response.body) == Some(88);
    if !rate_limited {
        return classified;
    }
    match classified {
        Readback::Unknown { detail, .. } => Readback::Unknown {
            retry_after_ms: crate::error::rate_limit_retry_after_ms(
                response,
                std::time::SystemTime::now(),
            ),
            detail,
        },
        other => other,
    }
}
