//! Known-id readback + delete for published media (M1.3 chunk C6, `H-15`).
//!
//! Readback: `GET /{media_id}?fields=id,permalink` on the Graph host.
//! A 200 whose `id` matches the requested media id is `Found`, carrying
//! the `permalink` as the url. A Graph error with code `100` AND
//! `error_subcode` `33` ("Unsupported get request. Object with ID ...
//! does not exist") is `Absent` — that pair is the only answer that
//! proves a media object is gone, which is what makes the manual-delete
//! `--verify-gone` flow possible. Everything else — 401/403 (including
//! code `190`), 429, 5xx, a transport failure, a malformed body, a 200
//! naming a different id, a bare 404 without the 100/33 pair — is
//! `Unknown`. Nothing here guesses: a failure never settles as `Absent`.
//!
//! Delete: the Instagram Graph API does not support deleting published
//! media at all, so there is no DELETE request to classify. The honest
//! outcome is [`DeleteOutcome::Unsupported`], returned with zero HTTP
//! requests; the local tombstone is written separately by the delete
//! orchestration (chunk C10), never by pretending a platform delete
//! happened. Mirrors the tri-state honesty of the YouTube (C1/C2) and
//! X (C4/C5) readback/delete semantics, with Instagram's own absence
//! proof (100/33 instead of a bare 404).

/// The sentence every surface serves for an Instagram delete attempt.
///
/// Exact wording from the M1.3 brief (`H-15`): it names the platform
/// limit and the one place a delete can actually happen.
pub const UNSUPPORTED_DELETE_MESSAGE: &str = "Instagram Graph API does not support \
     deleting published media; delete it in the Instagram app.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readback {
    Found {
        post_id: String,
        url: Option<String>,
    },
    Absent,
    Unknown {
        detail: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    Unsupported { detail: String },
}

/// The delete outcome for any published media id: always unsupported,
/// always the same sentence, and produced without any HTTP request.
#[must_use]
pub fn unsupported_delete() -> DeleteOutcome {
    DeleteOutcome::Unsupported {
        detail: UNSUPPORTED_DELETE_MESSAGE.to_owned(),
    }
}

/// A media id is a decimal string: non-empty, ASCII digits only.
#[must_use]
pub fn is_valid_media_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

/// The Graph error `(code, error_subcode)` of a body, when it carries an
/// error object with a numeric code.
fn graph_error(body: &str) -> Option<(Option<i64>, Option<i64>)> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = value.get("error")?;
    if !error.is_object() {
        return None;
    }
    Some((
        error.get("code").and_then(serde_json::Value::as_i64),
        error
            .get("error_subcode")
            .and_then(serde_json::Value::as_i64),
    ))
}

/// Classify one readback answer.
///
/// The 100/33 check runs before the status check: Meta answers that
/// error with a 400, and it is the only absence proof Instagram offers,
/// so no status — not even a bare 404 — settles as `Absent` without it.
#[must_use]
pub fn classify_readback(status: u16, body: &str, media_id: &str) -> Readback {
    if graph_error(body) == Some((Some(100), Some(33))) {
        return Readback::Absent;
    }
    if status != 200 {
        return Readback::Unknown {
            detail: format!("GET /{{media_id}} answered status {status}"),
        };
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Readback::Unknown {
            detail: "media readback body was not valid JSON".to_owned(),
        };
    };
    if value.get("error").is_some_and(|error| error.is_object()) {
        return Readback::Unknown {
            detail: "media readback answered 200 with a Graph error body".to_owned(),
        };
    }
    match value.get("id").and_then(serde_json::Value::as_str) {
        Some(id) if id == media_id => Readback::Found {
            post_id: id.to_owned(),
            url: value
                .get("permalink")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned),
        },
        Some(id) => Readback::Unknown {
            detail: format!("media readback named a different id ({id})"),
        },
        None => Readback::Unknown {
            detail: "media readback body had no id".to_owned(),
        },
    }
}
