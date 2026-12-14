//! The upload session's documented response shapes, as data.
//!
//! Two answers on this path carry no body at all, and both are *successes*:
//!
//! * **Initiate** — `POST …?uploadType=resumable` answers `200` with the session
//!   URL in the `Location` header and nothing in the body.
//! * **Resume** — a `PUT` of a chunk answers `308 Resume Incomplete` with the
//!   bytes it already holds in the `Range` header and nothing in the body.
//! * **Finalise** — a `PUT` with `Content-Range: bytes */{total}` and an empty
//!   body answers `200`/`201` with the video resource.
//!
//! A fake transport that answered either with JSON would be testing a protocol
//! Google does not implement. This table is what the protocol tests assert
//! against: the bodyless responses they script are exactly these.

use xpst_provider::{BodyShape, EndpointShape};

/// Successes on the upload path that carry no body.
pub const NO_BODY_RESPONSES: &[EndpointShape] = &[
    EndpointShape {
        provider: "youtube",
        endpoint: "videos.insert?uploadType=resumable (initiate)",
        success_statuses: &[200],
        body: BodyShape::Empty,
        required_headers: &[],
    },
    EndpointShape {
        provider: "youtube",
        endpoint: "upload session PUT (resume)",
        success_statuses: &[308],
        body: BodyShape::Empty,
        required_headers: &[],
    },
    // The finalise: `PUT {session}` with `Content-Range: bytes */{total}` and an
    // empty body ends the session and answers `200`/`201` with the video
    // resource. It is a different call from a chunk on the same URL, which is
    // why the registry names it separately.
    EndpointShape {
        provider: "youtube",
        endpoint: "upload session PUT (finalise)",
        success_statuses: &[200, 201],
        body: BodyShape::JsonObject,
        required_headers: &[],
    },
];
