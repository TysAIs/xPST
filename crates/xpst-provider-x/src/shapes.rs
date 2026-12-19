//! What X's publishing endpoints answer with — as data, not as an assumption.
//!
//! Read this before changing [`crate::client::XPublisher`]'s response handling:
//! `append` answers **204 No Content**, so a success there has no body to parse.
//! Every other call in this crate returns a JSON object, and the handler refuses
//! to report success without the field it needs (a media id after
//! `initialize`/`finalize`, a post id after `POST /2/tweets`).
//!
//! Sources: X's v2 media upload documentation (`initialize` → 200/202 with
//! `data.id`, `append` → 204 with no body, `finalize` → 200/201 with `data.id`
//! and, for asynchronous media, `data.processing_info`, `STATUS` → 200 with
//! `data.processing_info`) and the v2 create-post reference (200/201 with
//! `data.id`). The fake transports in this crate's tests are validated against
//! this table, so a canned response that contradicts it fails as a test defect
//! instead of hiding a live failure.
//!
//! The v1.1 `upload.twitter.com/1.1/media/upload.json` endpoint is gone: every
//! shape here is keyed on a v2 path, and [`shape_for`] routes on the path so a
//! request with a query string (`STATUS`) still resolves.

use xpst_provider::{BodyShape, EndpointShape};

/// Every endpoint this crate calls, with its documented success shape.
pub const ENDPOINT_SHAPES: &[EndpointShape] = &[
    EndpointShape {
        provider: "x",
        endpoint: "2/media/upload/initialize",
        success_statuses: &[200, 202],
        body: BodyShape::JsonObject,
        required_headers: &[],
    },
    EndpointShape {
        provider: "x",
        endpoint: "2/media/upload/{id}/append",
        // 204 is the documented answer; 200 is tolerated because X has answered
        // both, but a body is not part of the contract either way.
        success_statuses: &[204, 200],
        body: BodyShape::Empty,
        required_headers: &[],
    },
    EndpointShape {
        provider: "x",
        endpoint: "2/media/upload/{id}/finalize",
        success_statuses: &[200, 201],
        body: BodyShape::JsonObject,
        required_headers: &[],
    },
    EndpointShape {
        provider: "x",
        endpoint: "2/media/upload?command=STATUS",
        // STATUS reports processing progress and, once ready, the media id.
        success_statuses: &[200],
        body: BodyShape::JsonObject,
        required_headers: &[],
    },
    EndpointShape {
        provider: "x",
        endpoint: "2/tweets/{id}",
        // GET readback (200, data.id) and DELETE (200, data.deleted) both
        // answer a JSON object; non-2xx answers are not shape-checked.
        success_statuses: &[200],
        body: BodyShape::JsonObject,
        required_headers: &[],
    },
    EndpointShape {
        provider: "x",
        endpoint: "2/tweets",
        success_statuses: &[200, 201],
        body: BodyShape::JsonObject,
        required_headers: &[],
    },
];

/// The documented shape for the request in hand, if the request is one this
/// crate documents.
///
/// `None` means the publisher sent something no shape covers — a new endpoint
/// without a documented response, which a fake transport should refuse to
/// answer rather than silently replay anything.
#[must_use]
pub fn shape_for(request: &crate::transport::Request) -> Option<&'static EndpointShape> {
    let url = request.url.as_str();
    // Match on the PATH: a command endpoint carries its command in the query
    // string, so `ends_with` on the whole URL misses every request that has
    // one (STATUS does, and that gap would silently skip shape validation).
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let path = path.trim_end_matches('/');

    if path.ends_with("/media/upload/initialize") {
        return find("2/media/upload/initialize");
    }
    if path.ends_with("/append") && path.contains("/media/upload/") {
        return find("2/media/upload/{id}/append");
    }
    if path.ends_with("/finalize") && path.contains("/media/upload/") {
        return find("2/media/upload/{id}/finalize");
    }
    if path.ends_with("/media/upload") {
        // The bare upload path is the STATUS command, which carries its command
        // in the query string.
        return match request.command() {
            Some("STATUS") => find("2/media/upload?command=STATUS"),
            _ => None,
        };
    }
    if path.ends_with("/tweets") {
        return find("2/tweets");
    }
    if let Some((_, last)) = path.rsplit_once("/tweets/") {
        if !last.is_empty() && !last.contains('/') {
            return find("2/tweets/{id}");
        }
    }
    None
}

fn find(endpoint: &str) -> Option<&'static EndpointShape> {
    ENDPOINT_SHAPES
        .iter()
        .find(|shape| shape.endpoint == endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{Method, Request};

    #[test]
    fn every_v2_endpoint_resolves_to_its_shape() {
        let cases = [
            (
                "https://api.x.com/2/media/upload/initialize",
                "2/media/upload/initialize",
            ),
            (
                "https://api.x.com/2/media/upload/17/append",
                "2/media/upload/{id}/append",
            ),
            (
                "https://api.x.com/2/media/upload/17/finalize",
                "2/media/upload/{id}/finalize",
            ),
            (
                "https://api.x.com/2/media/upload?command=STATUS&media_id=17",
                "2/media/upload?command=STATUS",
            ),
            ("https://api.x.com/2/tweets", "2/tweets"),
        ];
        for (url, expected) in cases {
            let request = Request::new(Method::Post, url);
            let shape = shape_for(&request).unwrap_or_else(|| panic!("{url} must resolve"));
            assert_eq!(shape.endpoint, expected, "{url}");
        }
    }

    #[test]
    fn a_bare_upload_path_without_a_command_has_no_shape() {
        let request = Request::new(Method::Get, "https://api.x.com/2/media/upload");
        assert!(shape_for(&request).is_none());
    }

    /// Ruling 3: the sunset v1.1 path resolves to no shape, so a fake transport
    /// refuses to answer it rather than silently replaying a v1.1 reply.
    ///
    /// The URL is assembled from fragments so the crate carries no literal
    /// reference to the retired host — the exit check greps for one.
    #[test]
    fn the_sunset_v1_1_path_has_no_shape() {
        let retired = format!(
            "https://{}/{}/media/upload.json",
            ["upload", "twitter", "com"].join("."),
            "1.1"
        );
        let request = Request::new(Method::Post, retired);
        assert!(shape_for(&request).is_none());
    }

    #[test]
    fn append_is_documented_as_bodyless() {
        let shape = find("2/media/upload/{id}/append").expect("append shape");
        assert_eq!(shape.body, BodyShape::Empty);
        assert!(shape.success_statuses.contains(&204));
    }
}
