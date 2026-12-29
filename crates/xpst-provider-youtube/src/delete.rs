//! Known-id delete: `DELETE youtube/v3/videos?id={video_id}`.
//!
//! Chunk M1.3-C2 only. `204` -> `Deleted { already_absent: false }`;
//! `404` whose error body carries the `videoNotFound` reason ->
//! `Deleted { already_absent: true }` (the video is gone either way, which
//! is the state the caller asked for). Every other outcome — `401`/`403`,
//! `5xx`, a transport failure, a token failure, or a `404` that does not
//! prove `videoNotFound` — is `Pending`: the delete did not settle, and
//! nothing here guesses that it did. No live call is made by tests.

use crate::token::TokenSource;
use crate::transport::{HttpRequest, Method, Transport};

pub const VIDEOS_ENDPOINT: &str = "https://www.googleapis.com/youtube/v3/videos";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted { already_absent: bool },
    Pending { detail: String },
}

#[must_use]
pub fn delete_url(video_id: &str) -> String {
    format!("{VIDEOS_ENDPOINT}?id={video_id}")
}

/// Whether a Google error body carries the `videoNotFound` reason. The
/// structured `error.errors[].reason` is authoritative; the substring
/// fallback covers a body that is not quite the documented shape.
fn body_says_video_not_found(body: &[u8]) -> bool {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(errors) = value
            .get("error")
            .and_then(|error| error.get("errors"))
            .and_then(serde_json::Value::as_array)
        {
            return errors.iter().any(|entry| {
                entry.get("reason").and_then(serde_json::Value::as_str) == Some("videoNotFound")
            });
        }
    }
    String::from_utf8_lossy(body).contains("videoNotFound")
}

#[must_use]
pub fn classify_delete(status: u16, body: &[u8]) -> DeleteOutcome {
    match status {
        204 => DeleteOutcome::Deleted {
            already_absent: false,
        },
        404 if body_says_video_not_found(body) => DeleteOutcome::Deleted {
            already_absent: true,
        },
        _ => DeleteOutcome::Pending {
            detail: format!("videos.delete answered status {status}"),
        },
    }
}

pub async fn delete_video<T, K>(transport: &T, tokens: &K, video_id: &str) -> DeleteOutcome
where
    T: Transport,
    K: TokenSource,
{
    let token = match tokens.access_token().await {
        Ok(t) => t,
        Err(e) => {
            return DeleteOutcome::Pending {
                detail: format!("token unavailable: {e}"),
            }
        }
    };
    let request = HttpRequest::new(Method::Delete, delete_url(video_id))
        .with_header("Authorization", token.authorization_value());
    let resp = match transport.send(request).await {
        Ok(resp) => resp,
        Err(e) => {
            return DeleteOutcome::Pending {
                detail: format!("transport failed: {e}"),
            }
        }
    };
    // H-06: a single 401 earns one force-refresh and one retry.
    if resp.status == 401 {
        if let Ok(fresh) = tokens.force_refresh().await {
            let retry = HttpRequest::new(Method::Delete, delete_url(video_id))
                .with_header("Authorization", fresh.authorization_value());
            return match transport.send(retry).await {
                Ok(resp) => classify_delete(resp.status, &resp.body),
                Err(e) => DeleteOutcome::Pending {
                    detail: format!("transport failed after token refresh: {e}"),
                },
            };
        }
    }
    classify_delete(resp.status, &resp.body)
}
