//! Known-id delete: OAuth 1.0a signed DELETE /2/tweets/{id} (M1.3 chunk C4).
//!
//! 200 with data.deleted == true -> Deleted { already_absent: false };
//! 404, or a body carrying X code 144/34 or the v2 Not Found Error title
//! -> Deleted { already_absent: true } (the tweet is gone either way,
//! which is the state the caller asked for). Every other outcome --
//! 200 with deleted == false or a missing flag, 401/403, 429, 5xx, a
//! transport failure, or a credential failure -- is Pending: the delete
//! did not settle, and nothing here guesses that it did. Mirrors the
//! YouTube delete tri-state semantics (chunk C2). No live call in tests.

use crate::readback::body_says_not_found;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted {
        already_absent: bool,
    },
    Pending {
        detail: String,
        /// The longest rate-limit window X declared on the response
        /// that produced this `Pending`, in milliseconds (`C-09`):
        /// `max(Retry-After, reset_at - now)` over
        /// `x-user-limit-24hour-reset`, `x-app-limit-24hour-reset`,
        /// `x-rate-limit-reset` and `Retry-After`. `Some` only when a
        /// 429 (or code `88`) response carried a usable header.
        retry_after_ms: Option<i64>,
    },
}

#[must_use]
pub fn classify_delete(status: u16, body: &[u8]) -> DeleteOutcome {
    if status == 404 || body_says_not_found(body) {
        return DeleteOutcome::Deleted {
            already_absent: true,
        };
    }
    if status == 200 {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
            if value
                .get("data")
                .and_then(|data| data.get("deleted"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                return DeleteOutcome::Deleted {
                    already_absent: false,
                };
            }
        }
        return DeleteOutcome::Pending {
            detail: "DELETE /2/tweets/{id} answered 200 without data.deleted == true".to_owned(),
            retry_after_ms: None,
        };
    }
    DeleteOutcome::Pending {
        detail: format!("DELETE /2/tweets/{{id}} answered status {status}"),
        retry_after_ms: None,
    }
}

/// Classify a whole response, headers included (`C-09`): identical to
/// [`classify_delete`], except a rate-limited answer (HTTP 429, or a
/// body carrying X code `88`) also carries the longest declared window
/// as `retry_after_ms`, parsed from the reset / `Retry-After` headers
/// before they are dropped.
#[must_use]
pub fn classify_delete_response(response: &crate::transport::Response) -> DeleteOutcome {
    let classified = classify_delete(response.status, &response.body);
    let rate_limited =
        response.status == 429 || crate::readback::body_error_code(&response.body) == Some(88);
    if !rate_limited {
        return classified;
    }
    match classified {
        DeleteOutcome::Pending { detail, .. } => DeleteOutcome::Pending {
            retry_after_ms: crate::error::rate_limit_retry_after_ms(
                response,
                std::time::SystemTime::now(),
            ),
            detail,
        },
        other => other,
    }
}
