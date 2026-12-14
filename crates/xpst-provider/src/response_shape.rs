//! Documented response shapes, so a fake transport cannot invent success.
//!
//! The bug this exists for: X's chunked media upload answers `APPEND` with
//! **204 No Content**. A fake transport that replied `200 {"media_id": …}` to
//! APPEND made every test pass while the real handler called `serde_json` on an
//! empty body and reported "unreadable response body" against live X. The tests
//! were right about the protocol *sequence* and wrong about the *response*, and
//! nothing in the suite could notice, because the fake had no contract to
//! violate.
//!
//! A provider now declares, as data, what each endpoint it calls answers with:
//! the statuses that are success, and whether that success carries a JSON body
//! or nothing at all. Two consumers read the same table:
//!
//! * every fake transport validates each canned response against it — a fake
//!   that answers a bodyless endpoint with a JSON object fails loudly;
//! * the handler tests drive the real code with exactly the documented response,
//!   which is how "the fake and the real handler agree" is proven rather than
//!   assumed.
//!
//! Edit the table when the provider's documentation changes, never to match a
//! fake that disagrees with it.

use std::fmt;

/// What a successful response carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyShape {
    /// A success with no body at all (`204 No Content` is the common case).
    Empty,
    /// A success whose body is a JSON object the handler reads.
    JsonObject,
}

impl BodyShape {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::JsonObject => "json-object",
        }
    }
}

/// One endpoint's documented success shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointShape {
    /// The destination this endpoint belongs to (`x`, `youtube`, …).
    pub provider: &'static str,
    /// Stable label for the call, e.g. `media/upload?command=APPEND`.
    pub endpoint: &'static str,
    /// HTTP statuses that mean success for this call.
    pub success_statuses: &'static [u16],
    /// What a successful response carries.
    pub body: BodyShape,
    /// Response headers a success **must** carry, lowercased.
    ///
    /// This exists for the endpoints whose success is a status plus a header and
    /// nothing else. LinkedIn's `POST /rest/posts` is the case that forced it:
    /// it answers `201 Created` with an **empty body** and the post URN
    /// exclusively in `x-restli-id`. A handler that treated the 201 as success
    /// without reading that header would report a published post with no id —
    /// which is indistinguishable from an unconfirmed one, and worse, cannot be
    /// reconciled or deleted later. Declaring the header here makes "the 201
    /// arrived but the id did not" a shape violation the fake and the handler
    /// both catch, instead of a silent `post_id: ""`.
    ///
    /// Empty for every endpoint whose success is self-describing.
    pub required_headers: &'static [&'static str],
}

impl EndpointShape {
    /// Whether `status`/`body` is the response this endpoint documents.
    ///
    /// Non-2xx answers are not constrained here: their shapes are the error
    /// mapping's business, and each provider tests those separately.
    pub fn accepts(&self, status: u16, body: &[u8]) -> Result<(), ShapeViolation> {
        self.accepts_with_headers(status, body, &[])
    }

    /// Whether `status`/`body`/`headers` is the response this endpoint
    /// documents.
    ///
    /// The header half is checked only for a documented success status, and only
    /// against [`required_headers`](Self::required_headers). Header names are
    /// compared case-insensitively, as HTTP requires.
    pub fn accepts_with_headers(
        &self,
        status: u16,
        body: &[u8],
        headers: &[(String, String)],
    ) -> Result<(), ShapeViolation> {
        if !(200..300).contains(&status) {
            return Ok(());
        }
        if !self.success_statuses.contains(&status) {
            return Err(ShapeViolation {
                endpoint: self.endpoint,
                detail: format!(
                    "HTTP {status} is not a documented success status (documented: {:?})",
                    self.success_statuses
                ),
            });
        }
        match self.body {
            BodyShape::Empty if !is_empty_body(body) => {
                return Err(ShapeViolation {
                    endpoint: self.endpoint,
                    detail: format!(
                        "documented as bodyless, but the response carried {} bytes",
                        body.len()
                    ),
                })
            }
            // The empty case is caught by the handler-driven test as well: a
            // JSON endpoint must not be answered with nothing.
            BodyShape::JsonObject if is_empty_body(body) => {
                return Err(ShapeViolation {
                    endpoint: self.endpoint,
                    detail: "documented as a JSON body, but the response was empty".to_string(),
                })
            }
            _ => {}
        }
        for required in self.required_headers {
            let present = headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case(required) && !value.trim().is_empty()
            });
            if !present {
                return Err(ShapeViolation {
                    endpoint: self.endpoint,
                    detail: format!(
                        "documented as requiring the `{required}` response header, which was \
                         missing or empty"
                    ),
                });
            }
        }
        Ok(())
    }
}

impl fmt::Display for EndpointShape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{} (success {:?}, body {}",
            self.provider,
            self.endpoint,
            self.success_statuses,
            self.body.as_str()
        )?;
        if !self.required_headers.is_empty() {
            write!(f, ", required headers {:?}", self.required_headers)?;
        }
        write!(f, ")")
    }
}

/// A response that contradicts its endpoint's documented shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeViolation {
    pub endpoint: &'static str,
    pub detail: String,
}

impl fmt::Display for ShapeViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "response shape violation on {}: {}",
            self.endpoint, self.detail
        )
    }
}

impl std::error::Error for ShapeViolation {}

/// Whether a body is absent for protocol purposes. Whitespace-only counts as
/// absent: no provider promises meaningful content there, and parsing it is
/// exactly the mistake this module prevents.
#[must_use]
pub fn is_empty_body(body: &[u8]) -> bool {
    body.iter().all(u8::is_ascii_whitespace)
}

/// The documented shape for `endpoint`, or `None` if the provider never
/// documented that call — which is itself a defect worth failing on.
#[must_use]
pub fn shape_for<'a>(shapes: &'a [EndpointShape], endpoint: &str) -> Option<&'a EndpointShape> {
    shapes.iter().find(|shape| shape.endpoint == endpoint)
}

#[cfg(test)]
mod tests {
    use super::{is_empty_body, BodyShape, EndpointShape};

    const APPEND: EndpointShape = EndpointShape {
        provider: "x",
        endpoint: "media/upload?command=APPEND",
        success_statuses: &[204, 200],
        body: BodyShape::Empty,
        required_headers: &[],
    };
    const POST: EndpointShape = EndpointShape {
        provider: "x",
        endpoint: "2/tweets",
        success_statuses: &[200, 201],
        body: BodyShape::JsonObject,
        required_headers: &[],
    };
    /// LinkedIn's `POST /rest/posts`: `201` with an empty body and the post URN
    /// only in `x-restli-id`.
    const LINKEDIN_POST: EndpointShape = EndpointShape {
        provider: "linkedin",
        endpoint: "rest/posts",
        success_statuses: &[201],
        body: BodyShape::Empty,
        required_headers: &["x-restli-id"],
    };

    fn header(name: &str, value: &str) -> (String, String) {
        (name.to_owned(), value.to_owned())
    }

    #[test]
    fn a_bodyless_endpoint_accepts_204_and_rejects_a_json_ack() {
        assert!(APPEND.accepts(204, b"").is_ok());
        assert!(APPEND.accepts(200, b"").is_ok());
        assert!(
            APPEND.accepts(204, b"  \n ").is_ok(),
            "whitespace is no body"
        );
        let violation = APPEND
            .accepts(200, br#"{"media_id":123}"#)
            .expect_err("a JSON ack on a bodyless endpoint is a fake, not a contract");
        assert!(violation.detail.contains("bodyless"), "{violation}");
    }

    #[test]
    fn a_json_endpoint_rejects_an_empty_success() {
        assert!(POST.accepts(200, br#"{"data":{"id":"1"}}"#).is_ok());
        let violation = POST
            .accepts(200, b"")
            .expect_err("an empty body is not a documented success for a JSON endpoint");
        assert!(violation.detail.contains("empty"), "{violation}");
    }

    #[test]
    fn an_undocumented_success_status_is_a_violation() {
        let violation = POST
            .accepts(202, br#"{"data":{"id":"1"}}"#)
            .expect_err("202 is not documented for create-post");
        assert!(
            violation.detail.contains("not a documented success"),
            "{violation}"
        );
    }

    #[test]
    fn error_responses_are_the_error_mappers_business() {
        assert!(POST.accepts(429, b"").is_ok());
        assert!(POST.accepts(500, b"<html>").is_ok());
    }

    #[test]
    fn emptiness_is_protocol_emptiness() {
        assert!(is_empty_body(b""));
        assert!(is_empty_body(b"\r\n"));
        assert!(!is_empty_body(b"{}"));
    }

    /// The LinkedIn seam: a `201` whose body is empty is only a success when the
    /// id header arrived. Without it the handler would report a published post
    /// with no id, which cannot be reconciled or deleted.
    #[test]
    fn a_required_response_header_must_be_present_and_non_empty() {
        let ok = LINKEDIN_POST.accepts_with_headers(
            201,
            b"",
            &[header("x-restli-id", "urn:li:share:7000000000000000000")],
        );
        assert!(ok.is_ok(), "{ok:?}");

        let missing = LINKEDIN_POST
            .accepts_with_headers(201, b"", &[])
            .expect_err("a 201 with no x-restli-id is not a documented success");
        assert!(missing.detail.contains("x-restli-id"), "{missing}");
        assert!(missing.detail.contains("missing"), "{missing}");

        let empty = LINKEDIN_POST
            .accepts_with_headers(201, b"", &[header("x-restli-id", "   ")])
            .expect_err("an empty id header is no id");
        assert!(empty.detail.contains("x-restli-id"), "{empty}");
    }

    #[test]
    fn a_required_header_is_matched_case_insensitively_as_http_requires() {
        assert!(LINKEDIN_POST
            .accepts_with_headers(201, b"", &[header("X-Restli-Id", "urn:li:share:1")])
            .is_ok());
    }

    #[test]
    fn a_required_header_is_not_demanded_of_an_error_response() {
        // A 4xx is the error mapper's business; the header contract is about
        // success only.
        assert!(LINKEDIN_POST.accepts_with_headers(422, b"{}", &[]).is_ok());
    }

    #[test]
    fn the_display_names_the_required_headers_when_there_are_any() {
        assert_eq!(
            LINKEDIN_POST.to_string(),
            "linkedin/rest/posts (success [201], body empty, required headers [\"x-restli-id\"])"
        );
        assert_eq!(
            POST.to_string(),
            "x/2/tweets (success [200, 201], body json-object)"
        );
    }
}
