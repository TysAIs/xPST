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
    Deleted { already_absent: bool },
    Pending { detail: String },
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
        };
    }
    DeleteOutcome::Pending {
        detail: format!("DELETE /2/tweets/{{id}} answered status {status}"),
    }
}
