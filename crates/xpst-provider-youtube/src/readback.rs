//! Known-id readback: `GET youtube/v3/videos?part=status&id={video_id}`.
//!
//! Chunk M1.3-C1 only. Non-empty `items` on 200 -> Found; empty `items`
//! on 200 -> Absent; any other status, transport failure, token failure,
//! or malformed body -> Unknown. No live call is made by tests.

use crate::token::TokenSource;
use crate::transport::{HttpRequest, Method, Transport};

pub const VIDEOS_ENDPOINT: &str = "https://www.googleapis.com/youtube/v3/videos";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readback {
    Found,
    Absent,
    Unknown { detail: String },
}

#[must_use]
pub fn readback_url(video_id: &str) -> String {
    format!("{VIDEOS_ENDPOINT}?part=status&id={video_id}")
}

#[must_use]
pub fn classify_readback(status: u16, body: &[u8]) -> Readback {
    if status != 200 {
        return Readback::Unknown {
            detail: format!("videos.list answered status {status}"),
        };
    }
    let parsed: Result<serde_json::Value, _> = serde_json::from_slice(body);
    let Ok(value) = parsed else {
        return Readback::Unknown {
            detail: "videos.list body was not valid JSON".to_owned(),
        };
    };
    let Some(items) = value.get("items").and_then(serde_json::Value::as_array) else {
        return Readback::Unknown {
            detail: "videos.list body had no items array".to_owned(),
        };
    };
    if items.is_empty() {
        Readback::Absent
    } else {
        Readback::Found
    }
}

pub async fn readback<T, K>(transport: &T, tokens: &K, video_id: &str) -> Readback
where
    T: Transport,
    K: TokenSource,
{
    let token = match tokens.access_token().await {
        Ok(t) => t,
        Err(e) => {
            return Readback::Unknown {
                detail: format!("token unavailable: {e}"),
            }
        }
    };
    let request = HttpRequest::new(Method::Get, readback_url(video_id))
        .with_header("Authorization", token.authorization_value());
    let resp = match transport.send(request).await {
        Ok(resp) => resp,
        Err(e) => {
            return Readback::Unknown {
                detail: format!("transport failed: {e}"),
            }
        }
    };
    // H-06: a single 401 earns one force-refresh and one retry; the
    // refreshed answer is what gets classified.
    if resp.status == 401 {
        if let Ok(fresh) = tokens.force_refresh().await {
            let retry = HttpRequest::new(Method::Get, readback_url(video_id))
                .with_header("Authorization", fresh.authorization_value());
            return match transport.send(retry).await {
                Ok(resp) => classify_readback(resp.status, &resp.body),
                Err(e) => Readback::Unknown {
                    detail: format!("transport failed after token refresh: {e}"),
                },
            };
        }
    }
    classify_readback(resp.status, &resp.body)
}
