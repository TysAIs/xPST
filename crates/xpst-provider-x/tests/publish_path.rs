//! The publishing path, driven entirely through a fake transport.
//!
//! Nothing here touches the network: every request is captured as data and every
//! response is canned, so the assertions are about the protocol this crate
//! promises (request order, signed headers, priced refusals) rather than about
//! X's availability.
//!
//! The canned responses are modelled on what the live API actually answers,
//! which is the point of [`append_no_content`] returning `204` with a
//! zero-length body: a fake that answers `200 {"media_id":…}` to `append`
//! cannot fail the way the real endpoint would, and hid exactly that bug.
//!
//! # X API v2 (Ruling 3)
//!
//! Every media call is on `https://api.x.com/2`:
//! `POST /2/media/upload/initialize` (JSON, with `media_category`),
//! `POST /2/media/upload/{id}/append` (multipart, `segment_index` only),
//! `POST /2/media/upload/{id}/finalize` (empty body),
//! `GET /2/media/upload?command=STATUS&media_id={id}`. The v1.1
//! `upload.twitter.com/1.1/media/upload.json` endpoint is gone, and a test
//! asserts no request names it.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use serde_json::Value;
use xpst_provider_x::client::Clock;
use xpst_provider_x::{
    Body, CostCap, Credentials, DuplicatePolicy, Endpoints, Media, MediaSource, Method,
    PublicationLedger, PublishRequest, PublishedEntry, Request, Response, Transport,
    TransportError, Wait, XError, XPublisher, MAX_PROCESSING_POLLS, MEDIA_CHUNK_BYTES,
};

struct FakeTransport {
    requests: Vec<Request>,
    responses: VecDeque<Result<Response, TransportError>>,
    /// Served when the script is exhausted, so a bounded poll loop can be
    /// exercised without listing the same response twenty times.
    fallback: Option<Response>,
}

impl FakeTransport {
    fn new(responses: Vec<Response>) -> Self {
        Self::with_steps(responses.into_iter().map(Ok).collect())
    }

    fn with_steps(steps: Vec<Result<Response, TransportError>>) -> Self {
        Self {
            requests: Vec::new(),
            responses: steps.into(),
            fallback: None,
        }
    }

    fn repeating(mut self, response: Response) -> Self {
        self.fallback = Some(response);
        self
    }

    fn request_count(&self) -> usize {
        self.requests.len()
    }

    fn urls(&self) -> Vec<&str> {
        self.requests
            .iter()
            .map(|request| request.url.as_str())
            .collect()
    }
}

impl Transport for FakeTransport {
    fn send(&mut self, request: &Request) -> Result<Response, TransportError> {
        self.requests.push(request.clone());
        let next = match self.responses.pop_front() {
            Some(next) => next,
            None => match self.fallback.clone() {
                Some(response) => Ok(response),
                None => {
                    return Err(TransportError::PostSendIo(
                        "fake transport ran out of canned responses".into(),
                    ))
                }
            },
        };

        // Every canned *success* is checked against the endpoint's documented
        // shape. This is the test the X 204 class of bug needed: a fake that
        // answers a bodyless endpoint with a JSON object (or a JSON endpoint
        // with nothing) fails here, as a contradiction between the test and the
        // provider's own documentation. A scripted *failure* has no shape.
        if let Ok(response) = &next {
            let shape = xpst_provider_x::shapes::shape_for(request).unwrap_or_else(|| {
                panic!(
                    "{} {} has no documented response shape; add it to \
                     xpst_provider_x::shapes::ENDPOINT_SHAPES before faking a reply",
                    request.method, request.url
                )
            });
            shape
                .accepts(response.status, &response.body)
                .unwrap_or_else(|violation| panic!("{violation}\n  request: {request:?}"));
        }
        next
    }
}

struct FixedClock(i64);

impl Clock for FixedClock {
    fn now_unix(&self) -> i64 {
        self.0
    }
}

/// Records the pauses the client asked for without spending them, so a test can
/// show that media processing was waited on instead of ignored.
#[derive(Clone, Default)]
struct RecordedWaits(Rc<RefCell<Vec<u64>>>);

impl RecordedWaits {
    fn as_wait(&self) -> Box<dyn Wait> {
        Box::new(self.clone())
    }

    fn pauses(&self) -> Vec<u64> {
        self.0.borrow().clone()
    }
}

impl Wait for RecordedWaits {
    fn pause(&mut self, seconds: u64) {
        self.0.borrow_mut().push(seconds);
    }
}

fn credentials() -> Credentials {
    Credentials::new("ck-test", "cs-test", "at-test", "as-test")
}

fn publisher(responses: Vec<Response>) -> XPublisher<FakeTransport> {
    publisher_with(FakeTransport::new(responses))
}

fn publisher_with(transport: FakeTransport) -> XPublisher<FakeTransport> {
    XPublisher::new(transport, credentials()).with_endpoints(Endpoints::new("https://api.test/2"))
}

fn created(id: &str) -> Response {
    // POST /2/tweets answers 201 Created.
    Response::new(201, format!(r#"{{"data":{{"id":"{id}","text":"x"}}}}"#))
}

/// `POST /2/media/upload/initialize` answers 200/202 with `data.id`.
fn media_init() -> Response {
    Response::new(
        202,
        r#"{"data":{"id":"123","media_key":"3_123","expires_after_secs":86400}}"#,
    )
}

/// What `append` really returns: `204 No Content` and no body bytes.
fn append_no_content() -> Response {
    Response::new(204, "")
}

/// `finalize` with an explicit `succeeded`.
fn finalize_ready() -> Response {
    Response::new(
        200,
        r#"{"data":{"id":"123","media_key":"3_123","processing_info":{"state":"succeeded"}}}"#,
    )
}

fn finalize_pending() -> Response {
    Response::new(
        200,
        r#"{"data":{"id":"123","processing_info":{"state":"pending","check_after_secs":5,"progress_percent":0}}}"#,
    )
}

/// `finalize` with **no** `processing_info` at all — which means READY (`C-10`).
fn finalize_without_processing_info() -> Response {
    Response::new(200, r#"{"data":{"id":"123","media_key":"3_123"}}"#)
}

/// A transport that returns canned responses without the shape validation —
/// used only by tests that deliberately send an undocumented reply.
struct RawTransport {
    responses: std::collections::VecDeque<Response>,
    answered: usize,
}

impl RawTransport {
    fn new(responses: Vec<Response>) -> Self {
        Self {
            responses: std::collections::VecDeque::from(responses),
            answered: 0,
        }
    }

    fn request_count(&self) -> usize {
        // Only used to assert how many requests the handler made before
        // giving up, so counting what was answered is enough.
        self.answered
    }
}

impl Transport for RawTransport {
    fn send(&mut self, _request: &Request) -> Result<Response, TransportError> {
        let response = self.responses.pop_front().ok_or_else(|| {
            TransportError::PostSendIo("raw transport ran out of responses".into())
        })?;
        self.answered += 1;
        Ok(response)
    }
}

fn media_status(state: &str) -> Response {
    Response::new(
        200,
        format!(
            r#"{{"data":{{"id":"123","processing_info":{{"state":"{state}","check_after_secs":2,"progress_percent":50}}}}}}"#
        ),
    )
}

fn media_status_without_processing_info() -> Response {
    Response::new(200, r#"{"data":{"id":"123"}}"#)
}

fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn jpeg() -> Media {
    Media::new(
        MediaSource::Bytes(vec![0xFF, 0xD8, 0xFF, 0xE0]),
        "image/jpeg",
    )
}

// ── the text path ──────────────────────────────────────────────────────────

#[test]
fn text_post_is_signed_and_sent_verbatim() {
    let mut x = publisher(vec![created("111")]);
    let request = PublishRequest::text("acct-a", "shipping the rust rebuild");

    let published = x.publish(&request).expect("text post should publish");

    assert_eq!(published.post_id, "111");
    assert_eq!(published.url, "https://x.com/i/status/111");
    assert_eq!(published.cost.micros, 15_000);
    assert!(published.media_ids.is_empty());

    let transport = x.into_transport();
    assert_eq!(transport.request_count(), 1);
    let sent = &transport.requests[0];
    assert_eq!(sent.url, "https://api.test/2/tweets");
    let Body::Json(bytes) = &sent.body else {
        panic!("text post must be a JSON body");
    };
    let payload: Value = serde_json::from_slice(bytes).expect("post body is JSON");
    assert_eq!(payload["text"], "shipping the rust rebuild");
    assert!(payload.get("media").is_none());

    let authorization = sent.header_value("Authorization").expect("signed");
    assert!(authorization.starts_with("OAuth "));
    // RFC 5849 §3.5.1: the parameter name is NOT quoted (`C-01`).
    assert!(authorization.contains("oauth_signature_method=\"HMAC-SHA1\""));
    assert!(authorization.contains("oauth_signature=\""));
    assert!(
        !authorization.contains("\"oauth_signature_method\""),
        "a quoted parameter name is the C-01 defect: {authorization}"
    );
}

/// `H-10`: a media-only post omits `text` entirely.
#[test]
fn a_media_only_post_omits_the_text_field() {
    let mut x = publisher(vec![
        media_init(),
        append_no_content(),
        finalize_ready(),
        created("112"),
    ]);
    let request = PublishRequest::text("acct-a", "")
        .with_media(Media::video_bytes(vec![1_u8; 8]))
        .with_asset_key("sha256:clip-only");

    x.publish(&request).expect("a media-only post publishes");

    let transport = x.into_transport();
    let post = transport
        .requests
        .iter()
        .find(|request| request.url.ends_with("/tweets"))
        .expect("the post must be sent");
    let Body::Json(bytes) = &post.body else {
        panic!("the post must be JSON");
    };
    let payload: Value = serde_json::from_slice(bytes).expect("post body is JSON");
    assert!(
        payload.get("text").is_none(),
        "X rejects an empty text field beside media: {payload}"
    );
    assert_eq!(payload["media"]["media_ids"][0], "123");
}

// ── the media path, v2 ─────────────────────────────────────────────────────

#[test]
fn media_post_uploads_chunks_in_order_then_posts() {
    let total = MEDIA_CHUNK_BYTES * 2 + 10;
    let media = Media::video_bytes(vec![7_u8; total]);
    let mut x = publisher(vec![
        media_init(),
        append_no_content(),
        append_no_content(),
        append_no_content(),
        finalize_ready(),
        created("222"),
    ]);
    let request = PublishRequest::text("acct-a", "clip")
        .with_media(media)
        .with_asset_key("sha256:clip-1");

    let published = x.publish(&request).expect("media post should publish");
    assert_eq!(published.post_id, "222");
    assert_eq!(published.asset_key.as_deref(), Some("sha256:clip-1"));
    assert_eq!(
        published.media_ids,
        vec!["123".to_string()],
        "the receipt carries the media id (`M-07`)"
    );

    let transport = x.into_transport();
    let requests = &transport.requests;
    assert_eq!(requests.len(), 6, "initialize, 3 append, finalize, POST");

    // 1. initialize: JSON with the category (`C-10`).
    assert_eq!(
        requests[0].url, "https://api.test/2/media/upload/initialize",
        "the v2 initialize path"
    );
    let Body::Json(bytes) = &requests[0].body else {
        panic!("initialize must be a JSON body");
    };
    let payload: Value = serde_json::from_slice(bytes).expect("initialize body is JSON");
    assert_eq!(payload["media_type"], "video/mp4");
    assert_eq!(payload["total_bytes"], total);
    assert_eq!(
        payload["media_category"], "tweet_video",
        "a video without its category is processed as an image (`C-10`)"
    );

    // 2. append: multipart, `segment_index` only, `{id}` in the path.
    let expected_segments = [MEDIA_CHUNK_BYTES, MEDIA_CHUNK_BYTES, 10];
    for (index, expected_len) in expected_segments.iter().enumerate() {
        let request = &requests[1 + index];
        assert_eq!(
            request.url, "https://api.test/2/media/upload/123/append",
            "the media id is in the path, not a form field"
        );
        let Body::Multipart(part) = &request.body else {
            panic!("append must be multipart");
        };
        let expected_index = index.to_string();
        assert_eq!(
            field(&part.fields, "segment_index"),
            Some(expected_index.as_str())
        );
        assert_eq!(
            field(&part.fields, "command"),
            None,
            "v2 has no `command` field on append"
        );
        assert_eq!(
            field(&part.fields, "media_id"),
            None,
            "v2 has no `media_id` field on append"
        );
        assert_eq!(part.bytes.len(), *expected_len, "segment {index} size");
        assert_eq!(part.file_field, "media");
    }

    // 3. finalize: empty body, `{id}` in the path.
    assert_eq!(
        requests[4].url,
        "https://api.test/2/media/upload/123/finalize"
    );
    assert_eq!(requests[4].body, Body::Empty);

    // 4. the post.
    let Body::Json(bytes) = &requests[5].body else {
        panic!("post creation must be JSON");
    };
    let payload: Value = serde_json::from_slice(bytes).expect("post body is JSON");
    assert_eq!(payload["media"]["media_ids"][0], "123");
    assert_eq!(payload["text"], "clip");

    for request in requests {
        assert!(
            request
                .header_value("Authorization")
                .is_some_and(|value| value.starts_with("OAuth ")),
            "every request must be OAuth 1.0a signed"
        );
    }
}

/// Ruling 3: nothing names the sunset v1.1 host.
#[test]
fn no_request_names_the_sunset_v1_1_upload_host() {
    let mut x = publisher(vec![
        media_init(),
        append_no_content(),
        finalize_ready(),
        created("333"),
    ]);
    x.publish(
        &PublishRequest::text("acct-a", "clip")
            .with_media(Media::video_bytes(vec![3_u8; 16]))
            .with_asset_key("sha256:clip-v2"),
    )
    .expect("published");

    let transport = x.into_transport();
    for url in transport.urls() {
        assert!(
            !url.contains("upload.twitter.com"),
            "the v1.1 upload host was sunset: {url}"
        );
        assert!(
            !url.contains("media/upload.json"),
            "the v1.1 upload path was sunset: {url}"
        );
        assert!(url.starts_with("https://api.test/2/"), "{url}");
    }
}

/// The regression test for the audit's C4 finding.
///
/// `append` answers `204 No Content` with an empty body. A client that insists
/// on parsing JSON from every 2xx fails on the first segment against the live
/// API, so no media post can ever be published — which is exactly what the
/// previous fake (`200` + a JSON body) could not reveal.
#[test]
fn an_append_returning_204_with_no_body_is_a_success() {
    let mut x = publisher(vec![
        media_init(),
        append_no_content(),
        finalize_ready(),
        created("333"),
    ]);
    let request = PublishRequest::text("acct-a", "one segment")
        .with_media(Media::video_bytes(vec![3_u8; 16]))
        .with_asset_key("sha256:clip-204");

    let published = x
        .publish(&request)
        .expect("a 204 from append must not be an error");

    assert_eq!(published.post_id, "333");
    let transport = x.into_transport();
    assert_eq!(
        transport.urls(),
        vec![
            "https://api.test/2/media/upload/initialize",
            "https://api.test/2/media/upload/123/append",
            "https://api.test/2/media/upload/123/finalize",
            "https://api.test/2/tweets",
        ],
        "initialize, one append, finalize, POST"
    );
    let Body::Multipart(part) = &transport.requests[1].body else {
        panic!("append must be multipart");
    };
    assert_eq!(field(&part.fields, "segment_index"), Some("0"));
    assert_eq!(transport.requests[1].method, Method::Post);
}

/// The mirror image of the 204 case: an `append` that fails is still an error.
#[test]
fn an_append_that_fails_is_still_an_error() {
    let mut x = publisher(vec![
        media_init(),
        Response::new(400, r#"{"errors":[{"code":324,"message":"bad segment"}]}"#),
    ]);
    let request = PublishRequest::text("acct-a", "one segment")
        .with_media(Media::video_bytes(vec![3_u8; 16]))
        .with_asset_key("sha256:clip-400");

    let error = x
        .publish(&request)
        .expect_err("a 400 from append must not be swallowed");

    assert_eq!(error.code(), "X_API_ERROR");
    assert!(matches!(error, XError::Api { status: 400, .. }));
    assert_eq!(
        x.into_transport().request_count(),
        2,
        "no finalize after a failed append"
    );
}

/// `H-05`: a retryable `append` failure is retried, and the segment index is
/// unchanged — which is what makes the retry idempotent.
#[test]
fn a_retryable_append_failure_is_retried_with_the_same_segment_index() {
    let waits = RecordedWaits::default();
    let mut x = publisher_with(FakeTransport::with_steps(vec![
        Ok(media_init()),
        Err(TransportError::Timeout),
        Ok(append_no_content()),
        Ok(finalize_ready()),
        Ok(created("334")),
    ]))
    .with_wait(waits.as_wait());
    let request = PublishRequest::text("acct-a", "retry")
        .with_media(Media::video_bytes(vec![4_u8; 8]))
        .with_asset_key("sha256:clip-retry");

    x.publish(&request).expect("the retry must succeed");

    let transport = x.into_transport();
    let appends: Vec<&Request> = transport
        .requests
        .iter()
        .filter(|request| request.url.ends_with("/append"))
        .collect();
    assert_eq!(appends.len(), 2, "one failure, one retry");
    for append in appends {
        let Body::Multipart(part) = &append.body else {
            panic!("append must be multipart");
        };
        assert_eq!(
            field(&part.fields, "segment_index"),
            Some("0"),
            "the retried segment keeps its index"
        );
    }
    assert_eq!(waits.pauses(), vec![2], "a bounded backoff, not a spin");
}

/// `H-05`: a segment that keeps failing is bounded.
#[test]
fn an_append_that_keeps_failing_is_bounded() {
    let waits = RecordedWaits::default();
    let mut steps: Vec<Result<Response, TransportError>> = vec![Ok(media_init())];
    for _ in 0..=xpst_provider_x::MAX_SEGMENT_RETRIES {
        steps.push(Err(TransportError::Timeout));
    }
    let mut x = publisher_with(FakeTransport::with_steps(steps)).with_wait(waits.as_wait());
    let request = PublishRequest::text("acct-a", "never lands")
        .with_media(Media::video_bytes(vec![5_u8; 8]))
        .with_asset_key("sha256:clip-bounded");

    let error = x
        .publish(&request)
        .expect_err("a segment that never lands must be abandoned");

    assert_eq!(error.code(), "X_TRANSPORT_ERROR");
    assert_eq!(
        x.into_transport().request_count(),
        1 + xpst_provider_x::MAX_SEGMENT_RETRIES as usize + 1,
        "initialize plus the bounded attempts"
    );
}

#[test]
fn a_finalize_returning_json_is_read_before_posting() {
    let mut x = publisher(vec![
        media_init(),
        append_no_content(),
        finalize_ready(),
        created("444"),
    ]);
    let request = PublishRequest::text("acct-a", "finalize json")
        .with_media(Media::video_bytes(vec![4_u8; 8]))
        .with_asset_key("sha256:clip-json");

    let published = x.publish(&request).expect("succeeded media may post");
    assert_eq!(published.post_id, "444");

    let transport = x.into_transport();
    assert_eq!(transport.request_count(), 4);
    assert_eq!(
        transport.requests[2].url,
        "https://api.test/2/media/upload/123/finalize"
    );
    // No STATUS poll: finalize already said `succeeded`.
    assert!(
        transport
            .requests
            .iter()
            .all(|request| !request.url.contains("command=STATUS")),
        "an explicit succeeded state needs no status poll"
    );
}

/// `C-10`: absent `processing_info` on a 2xx `finalize` means READY, so an image
/// upload completes in **zero** `STATUS` polls.
#[test]
fn an_absent_processing_info_on_finalize_completes_with_zero_status_polls() {
    let waits = RecordedWaits::default();
    let mut x = publisher_with(FakeTransport::new(vec![
        media_init(),
        append_no_content(),
        finalize_without_processing_info(),
        created("445"),
    ]))
    .with_wait(waits.as_wait());
    let request = PublishRequest::text("acct-a", "an image")
        .with_media(jpeg())
        .with_asset_key("sha256:image-1");

    let published = x
        .publish(&request)
        .expect("an image needs no processing wait");

    assert_eq!(published.post_id, "445");
    let transport = x.into_transport();
    assert_eq!(
        transport
            .requests
            .iter()
            .filter(|request| request.url.contains("command=STATUS"))
            .count(),
        0,
        "C-10: absent processing_info on finalize is ready, not twenty polls"
    );
    assert!(
        waits.pauses().is_empty(),
        "no wait at all for a synchronous asset"
    );
    // The image's category is `tweet_image`.
    let Body::Json(bytes) = &transport.requests[0].body else {
        panic!("initialize must be JSON");
    };
    let payload: Value = serde_json::from_slice(bytes).expect("initialize body is JSON");
    assert_eq!(payload["media_category"], "tweet_image");
}

#[test]
fn a_pending_processing_state_waits_and_polls_status_before_posting() {
    let waits = RecordedWaits::default();
    let mut x = publisher_with(FakeTransport::new(vec![
        media_init(),
        append_no_content(),
        finalize_pending(),
        media_status("in_progress"),
        media_status("succeeded"),
        created("555"),
    ]))
    .with_wait(waits.as_wait());
    let request = PublishRequest::text("acct-a", "still processing")
        .with_media(Media::video_bytes(vec![5_u8; 8]))
        .with_asset_key("sha256:clip-pending");

    let published = x
        .publish(&request)
        .expect("the media became ready inside the bound");

    assert_eq!(published.post_id, "555");
    assert_eq!(
        waits.pauses(),
        vec![5, 2],
        "the client waits what finalize and STATUS ask for, then stops"
    );

    let transport = x.into_transport();
    assert_eq!(transport.request_count(), 6);
    let statuses: Vec<&Request> = transport
        .requests
        .iter()
        .filter(|request| request.url.contains("command=STATUS"))
        .collect();
    assert_eq!(statuses.len(), 2, "pending → in_progress → succeeded");
    for status in statuses {
        assert_eq!(status.method, Method::Get);
        assert_eq!(
            status.url,
            "https://api.test/2/media/upload?command=STATUS&media_id=123"
        );
        assert!(
            status
                .header_value("Authorization")
                .is_some_and(|value| value.starts_with("OAuth ")),
            "the STATUS query string is part of the signed parameter set"
        );
    }
    assert_eq!(
        transport
            .requests
            .last()
            .map(|request| request.url.as_str()),
        Some("https://api.test/2/tweets"),
        "the post is only sent after the media was confirmed"
    );
}

/// `H-05`: a `check_after_secs` outside `1..=60` is clamped.
#[test]
fn an_out_of_range_check_after_secs_is_clamped() {
    let waits = RecordedWaits::default();
    let mut x = publisher_with(FakeTransport::new(vec![
        media_init(),
        append_no_content(),
        Response::new(
            200,
            r#"{"data":{"id":"123","processing_info":{"state":"pending","check_after_secs":0}}}"#,
        ),
        Response::new(
            200,
            r#"{"data":{"id":"123","processing_info":{"state":"pending","check_after_secs":9999}}}"#,
        ),
        media_status("succeeded"),
        created("556"),
    ]))
    .with_wait(waits.as_wait());
    let request = PublishRequest::text("acct-a", "clamped")
        .with_media(Media::video_bytes(vec![6_u8; 8]))
        .with_asset_key("sha256:clip-clamp");

    x.publish(&request).expect("published");

    assert_eq!(
        waits.pauses(),
        vec![
            xpst_provider_x::MIN_POLL_WAIT_SECS,
            xpst_provider_x::MAX_POLL_WAIT_SECS
        ],
        "0 becomes 1 s and 9999 becomes 60 s"
    );
}

#[test]
fn processing_that_never_succeeds_is_bounded_and_never_posts() {
    let waits = RecordedWaits::default();
    let mut x = publisher_with(
        FakeTransport::new(vec![media_init(), append_no_content(), finalize_pending()])
            .repeating(media_status("pending")),
    )
    .with_wait(waits.as_wait());
    let request = PublishRequest::text("acct-a", "never ready")
        .with_media(Media::video_bytes(vec![6_u8; 8]))
        .with_asset_key("sha256:clip-stuck");

    let error = x
        .publish(&request)
        .expect_err("unprocessed media must not be posted");

    assert_eq!(error.code(), "X_MEDIA_UNCONFIRMED");
    match &error {
        XError::MediaProcessingUnconfirmed {
            state,
            polls,
            media_id,
        } => {
            assert_eq!(state, "pending");
            assert_eq!(*polls, MAX_PROCESSING_POLLS);
            assert_eq!(media_id, "123");
        }
        other => panic!("wrong error: {other:?}"),
    }
    assert!(!error.retryable());

    assert_eq!(
        waits.pauses().len(),
        MAX_PROCESSING_POLLS,
        "the wait is bounded, not unbounded"
    );
    let transport = x.into_transport();
    assert_eq!(
        transport.request_count(),
        3 + MAX_PROCESSING_POLLS,
        "initialize, append, finalize and the bounded STATUS polls — never a post"
    );
    assert!(
        transport
            .requests
            .iter()
            .all(|request| request.url != "https://api.test/2/tweets"),
        "nothing is published while the media is unconfirmed"
    );
}

/// `C-10`'s other half: an absent `processing_info` on a **`STATUS`** answer is
/// still "not ready", because a status that says nothing is not a success.
#[test]
fn an_absent_processing_info_on_status_is_unconfirmed_and_never_posts() {
    let waits = RecordedWaits::default();
    let mut x = publisher_with(
        FakeTransport::new(vec![media_init(), append_no_content(), finalize_pending()])
            .repeating(media_status_without_processing_info()),
    )
    .with_wait(waits.as_wait());
    let request = PublishRequest::text("acct-a", "no processing info")
        .with_media(Media::video_bytes(vec![7_u8; 8]))
        .with_asset_key("sha256:clip-absent");

    let error = x
        .publish(&request)
        .expect_err("a missing processing_info on STATUS is not a ready signal");

    assert_eq!(error.code(), "X_MEDIA_UNCONFIRMED");
    match error {
        XError::MediaProcessingUnconfirmed { state, polls, .. } => {
            assert_eq!(state, "absent", "the absence itself is reported");
            assert_eq!(polls, MAX_PROCESSING_POLLS);
        }
        other => panic!("wrong error: {other:?}"),
    }
    let transport = x.into_transport();
    assert!(
        transport
            .requests
            .iter()
            .all(|request| request.url != "https://api.test/2/tweets"),
        "a missing processing_info on STATUS must never publish"
    );
}

#[test]
fn a_failed_processing_state_is_reported_without_polling() {
    let waits = RecordedWaits::default();
    let mut x = publisher_with(
        FakeTransport::new(vec![
            media_init(),
            append_no_content(),
            Response::new(
                200,
                r#"{"data":{"id":"123","processing_info":{"state":"failed","error_code":1,"error_name":"InvalidMedia"}}}"#,
            ),
        ])
        .repeating(media_status("succeeded")),
    )
    .with_wait(waits.as_wait());
    let request = PublishRequest::text("acct-a", "bad media")
        .with_media(Media::video_bytes(vec![8_u8; 8]))
        .with_asset_key("sha256:clip-failed");

    let error = x.publish(&request).expect_err("failed media is terminal");

    assert_eq!(error.code(), "X_API_ERROR");
    assert!(
        error.to_string().contains("InvalidMedia"),
        "X's own reason is carried through: {error}"
    );
    assert!(waits.pauses().is_empty(), "failed needs no wait");
    assert_eq!(
        x.into_transport().request_count(),
        3,
        "no STATUS poll after a terminal failure"
    );
}

/// The other half of the same bug class: an empty body from an endpoint whose
/// contract *is* JSON must not be read as success.
#[test]
fn an_empty_body_on_a_json_endpoint_is_not_a_success() {
    // Deliberately contradicts the documented shape (initialize is a JSON
    // endpoint), so it drives a transport that does not enforce the registry.
    let mut x = XPublisher::new(
        RawTransport::new(vec![Response::new(202, "")]),
        credentials(),
    )
    .with_endpoints(Endpoints::new("https://api.test/2"));
    let request = PublishRequest::text("acct-a", "clip")
        .with_media(Media::video_bytes(vec![9_u8; 4]))
        .with_asset_key("sha256:clip-empty-init");

    let error = x
        .publish(&request)
        .expect_err("initialize with no body cannot yield a media id");

    assert_eq!(error.code(), "X_API_ERROR");
    assert!(matches!(error, XError::Api { status: 202, .. }));
    assert_eq!(x.into_transport().request_count(), 1);
}

#[test]
fn an_unreadable_body_on_a_json_endpoint_is_not_a_success() {
    let mut x = publisher(vec![Response::new(201, "<html>proxy error</html>")]);

    let error = x
        .publish(&PublishRequest::text("acct-a", "clip"))
        .expect_err("an unparseable body is not a post id");

    // A truncated 2xx on `POST /2/tweets` may have created the tweet, so it is
    // unconfirmed rather than a clean failure (`H-03`).
    assert_eq!(error.code(), "X_POST_UNCONFIRMED");
    assert!(error.to_string().contains("unreadable body"));
}

// ── cost ───────────────────────────────────────────────────────────────────

#[test]
fn url_post_is_flagged_as_the_costlier_tier_without_touching_it() {
    let x = publisher(vec![]);
    let request = PublishRequest::text("acct-a", "read this https://example.com/rust");

    let report = x.preflight(std::slice::from_ref(&request));

    assert!(
        report.is_fully_publishable(),
        "no cap was set, so nothing may be refused"
    );
    let plan = &report.plans[0];
    assert!(plan.has_url);
    assert_eq!(plan.cost.micros, 200_000);
    assert_eq!(plan.cost.usd(), "$0.200");
    assert_eq!(plan.cost.multiplier_tenths(), 133);
    assert_eq!(
        request.text, "read this https://example.com/rust",
        "preflight must never edit the text"
    );
    assert_eq!(x.into_transport().request_count(), 0);
}

#[test]
fn cost_cap_refuses_the_expensive_post_and_keeps_the_link() {
    let x = publisher(vec![]).with_cost_cap(CostCap::from_micros(50_000));
    let requests = vec![
        PublishRequest::text("acct-a", "plain update"),
        PublishRequest::text("acct-a", "the link is https://example.com/x"),
    ];

    let report = x.preflight(&requests);

    assert!(report.plans[0].decision.is_publish());
    let refusal = report.plans[1].refusal().expect("URL post exceeds the cap");
    assert_eq!(refusal.code(), "X_COST_CAP_EXCEEDED");
    assert!(matches!(
        refusal.to_error(),
        XError::CostCapExceeded {
            planned_micros: 215_000,
            cap_micros: 50_000
        }
    ));
    assert_eq!(requests[1].text, "the link is https://example.com/x");
    assert_eq!(report.total_micros, 15_000, "a refused post is not charged");
}

/// `H-09`: the cap is cumulative, so the *second* post is refused even though
/// each post alone fits.
#[test]
fn a_cumulative_cost_cap_blocks_the_second_post() {
    // $0.25 cap: one $0.200 link post fits, a second does not.
    let mut x =
        publisher(vec![created("1"), created("2")]).with_cost_cap(CostCap::from_micros(250_000));

    let first = PublishRequest::text("acct-a", "https://youtube.com/@channel");
    x.publish(&first).expect("the first link post fits");
    assert_eq!(x.spent_micros(), 200_000);

    let second = PublishRequest::text("acct-a", "https://youtube.com/@other");
    let error = x
        .publish(&second)
        .expect_err("the second link post exceeds the remaining budget");
    assert_eq!(error.code(), "X_COST_CAP_EXCEEDED");
    match error {
        XError::CostCapExceeded {
            planned_micros,
            cap_micros,
        } => {
            assert_eq!(planned_micros, 400_000, "spent + this");
            assert_eq!(cap_micros, 250_000);
        }
        other => panic!("wrong error: {other:?}"),
    }
    assert_eq!(
        x.into_transport().request_count(),
        1,
        "the refused post spent nothing"
    );
}

/// `H-09`: `https://youtube.com/@channel` is a URL, so it prices at $0.200.
#[test]
fn an_at_path_url_prices_at_the_url_tier() {
    let x = publisher(vec![]);
    let request = PublishRequest::text("acct-a", "https://youtube.com/@channel");
    let report = x.preflight(std::slice::from_ref(&request));
    assert!(report.plans[0].has_url);
    assert_eq!(report.plans[0].cost.usd(), "$0.200");
}

// ── duplicates ─────────────────────────────────────────────────────────────

#[test]
fn the_same_asset_on_a_second_account_is_refused_before_any_request() {
    let ledger = PublicationLedger::from_entries(vec![PublishedEntry::new(
        "sha256:clip-1",
        "acct-a",
        1_700_000_000,
        Some("111".to_string()),
    )]);
    let mut x = publisher(vec![media_init(), append_no_content(), finalize_ready()])
        .with_ledger(ledger)
        .with_clock(Box::new(FixedClock(1_700_000_000 + 86_400)));

    let request = PublishRequest::text("acct-b", "the same clip")
        .with_media(Media::video_bytes(vec![1_u8, 2, 3]))
        .with_asset_key("sha256:clip-1");

    let error = x
        .publish(&request)
        .expect_err("second account must be refused");

    assert_eq!(error.code(), "X_DUPLICATE_ACROSS_ACCOUNTS");
    assert!(!error.retryable());
    match &error {
        XError::DuplicateAcrossAccounts {
            other_account,
            asset_key,
            ..
        } => {
            assert_eq!(other_account, "acct-a");
            assert_eq!(asset_key, "sha256:clip-1");
        }
        other => panic!("wrong error: {other:?}"),
    }
    assert_eq!(
        x.into_transport().request_count(),
        0,
        "the refusal must happen before initialize — no bytes, no money"
    );
}

#[test]
fn the_documented_duplicate_window_has_no_expiry() {
    let ledger = PublicationLedger::from_entries(vec![PublishedEntry::new(
        "sha256:clip-1",
        "acct-a",
        1_600_000_000,
        None,
    )]);
    let ten_years_later = 1_600_000_000 + 10 * 365 * 86_400;
    let mut x = publisher(vec![])
        .with_ledger(ledger)
        .with_clock(Box::new(FixedClock(ten_years_later)));

    let request = PublishRequest::text("acct-b", "same asset")
        .with_media(Media::video_bytes(vec![1_u8]))
        .with_asset_key("sha256:clip-1");

    let error = x
        .publish(&request)
        .expect_err("the documented rule has no time bound");
    assert_eq!(error.code(), "X_DUPLICATE_ACROSS_ACCOUNTS");

    // A caller that deliberately weakens the policy gets the finite behaviour.
    let finite = publisher(vec![])
        .with_duplicate_policy(DuplicatePolicy::within(7 * 86_400))
        .with_ledger(PublicationLedger::from_entries(vec![PublishedEntry::new(
            "sha256:clip-1",
            "acct-a",
            1_600_000_000,
            None,
        )]))
        .with_clock(Box::new(FixedClock(ten_years_later)));
    assert!(finite
        .preflight(std::slice::from_ref(&request))
        .is_fully_publishable());
}

// ── text limits ────────────────────────────────────────────────────────────

#[test]
fn over_length_text_is_refused_with_the_measured_count() {
    let text = "a".repeat(281);
    let mut x = publisher(vec![]);
    let request = PublishRequest::text("acct-a", &text);

    let error = x
        .publish(&request)
        .expect_err("281 characters is over the limit");

    assert_eq!(error.code(), "X_TEXT_TOO_LONG");
    match error {
        XError::TextTooLong { measured, limit } => {
            assert_eq!(measured, 281);
            assert_eq!(limit, 280);
        }
        other => panic!("wrong error: {other:?}"),
    }
    assert_eq!(x.into_transport().request_count(), 0);
    assert_eq!(
        request.text.chars().count(),
        281,
        "refused, never truncated"
    );
}

/// `H-10`: a long URL weighs 23, so a post that is 300 characters but carries a
/// link is inside the limit.
#[test]
fn a_long_url_weighs_twenty_three_units() {
    let url = "https://example.com/a/very/long/path?with=query&and=more";
    let text = format!("{url} {}", "a".repeat(250));
    let mut x = publisher(vec![created("777")]);
    let request = PublishRequest::text("acct-a", &text);
    assert!(
        request.text.chars().count() > 280,
        "the raw text is over 280 characters"
    );
    assert_eq!(request.text_length(), 23 + 1 + 250);
    x.publish(&request)
        .expect("the weighted length is inside the limit");
}

/// `H-10`: CJK weighs two per character, so 150 ideographs are 300 units.
#[test]
fn cjk_text_is_measured_at_two_units_per_character() {
    let text = "日".repeat(150);
    let mut x = publisher(vec![]);
    let request = PublishRequest::text("acct-a", &text);
    assert_eq!(request.text_length(), 300);
    let error = x
        .publish(&request)
        .expect_err("300 weighted units is over 280");
    assert_eq!(error.code(), "X_TEXT_TOO_LONG");
}

// ── media validation ───────────────────────────────────────────────────────

/// `H-10`: five images are refused before any upload.
#[test]
fn five_images_are_refused_before_any_upload() {
    let mut x = publisher(vec![]);
    let images = (0..5).map(|_| jpeg()).collect();
    let request = PublishRequest::text("acct-a", "five")
        .with_media_items(images)
        .with_asset_key("sha256:five");

    let error = x.publish(&request).expect_err("five images is too many");
    assert_eq!(error.code(), "X_TOO_MANY_MEDIA");
    assert_eq!(x.into_transport().request_count(), 0);
}

/// `H-10`: a video mixed with an image is refused before any upload.
#[test]
fn a_video_mixed_with_an_image_is_refused_before_any_upload() {
    let mut x = publisher(vec![]);
    let request = PublishRequest::text("acct-a", "mixed")
        .with_media_items(vec![Media::video_bytes(vec![1_u8; 8]), jpeg()])
        .with_asset_key("sha256:mixed");

    let error = x.publish(&request).expect_err("a mixed post is refused");
    assert_eq!(error.code(), "X_MIXED_MEDIA");
    assert_eq!(x.into_transport().request_count(), 0);
}

/// `H-10`: an image over 5 MiB is refused before any upload.
#[test]
fn an_oversize_image_is_refused_before_any_upload() {
    let mut x = publisher(vec![]);
    let request = PublishRequest::text("acct-a", "big")
        .with_media(Media::new(
            MediaSource::Bytes(vec![0u8; 6 * 1024 * 1024]),
            "image/png",
        ))
        .with_asset_key("sha256:big");

    let error = x
        .publish(&request)
        .expect_err("6 MiB is over the image cap");
    assert_eq!(error.code(), "X_MEDIA_TOO_LARGE");
    assert_eq!(x.into_transport().request_count(), 0);
}

/// `M-07`: a multi-image post uploads each image and posts all the ids.
#[test]
fn a_multi_image_post_uploads_each_image_and_posts_all_ids() {
    let mut x = publisher(vec![
        Response::new(202, r#"{"data":{"id":"1"}}"#),
        append_no_content(),
        finalize_without_processing_info(),
        Response::new(202, r#"{"data":{"id":"2"}}"#),
        append_no_content(),
        finalize_without_processing_info(),
        created("888"),
    ]);
    let request = PublishRequest::text("acct-a", "two images")
        .with_media_items(vec![jpeg(), jpeg()])
        .with_asset_key("sha256:two");

    let published = x.publish(&request).expect("two images publish");
    assert_eq!(published.media_ids, vec!["1".to_string(), "2".to_string()]);

    let transport = x.into_transport();
    let post = transport
        .requests
        .iter()
        .find(|request| request.url.ends_with("/tweets"))
        .expect("the post must be sent");
    let Body::Json(bytes) = &post.body else {
        panic!("the post must be JSON");
    };
    let payload: Value = serde_json::from_slice(bytes).expect("post body is JSON");
    assert_eq!(payload["media"]["media_ids"][0], "1");
    assert_eq!(payload["media"]["media_ids"][1], "2");
}

// ── the ambiguous post ─────────────────────────────────────────────────────

/// `H-03`: a pre-send failure on `POST /2/tweets` is a plain transport failure.
#[test]
fn a_pre_send_failure_on_the_post_is_not_unconfirmed() {
    let mut x = publisher_with(FakeTransport::with_steps(vec![Err(
        TransportError::PreSend("dns error: no such host".into()),
    )]));

    let error = x
        .publish(&PublishRequest::text("acct-a", "hello"))
        .expect_err("a DNS failure is a failure");

    assert_eq!(error.code(), "X_TRANSPORT_ERROR");
    assert!(!matches!(error, XError::Unconfirmed { .. }));
}

/// `H-03`: a timeout on `POST /2/tweets` may have created the tweet.
#[test]
fn a_timeout_on_the_post_is_unconfirmed() {
    let mut x = publisher_with(FakeTransport::with_steps(vec![Err(
        TransportError::Timeout,
    )]));

    let error = x
        .publish(&PublishRequest::text("acct-a", "hello"))
        .expect_err("a timeout may have landed");

    assert_eq!(error.code(), "X_POST_UNCONFIRMED");
    assert!(
        !error.retryable(),
        "an unconfirmed post is never retried blind"
    );
    assert!(error.to_string().contains("timeline"));
}

/// `H-03`: a 502/503/504 from the gateway may have committed the tweet.
#[test]
fn a_gateway_error_on_the_post_is_unconfirmed() {
    for status in [502_u16, 503, 504] {
        let mut x = publisher(vec![Response::new(status, "Bad Gateway")]);
        let error = x
            .publish(&PublishRequest::text("acct-a", "hello"))
            .expect_err("a gateway error may have landed");
        assert_eq!(error.code(), "X_POST_UNCONFIRMED", "HTTP {status}");
    }
}

/// `H-03`: a truncated 201 is unconfirmed, and the media ids are carried so the
/// operator can find the upload.
#[test]
fn a_truncated_201_is_unconfirmed_and_carries_the_media_ids() {
    let mut x = publisher(vec![
        media_init(),
        append_no_content(),
        finalize_ready(),
        Response::new(201, r#"{"data":{"id":"#),
    ]);
    let request = PublishRequest::text("acct-a", "clip")
        .with_media(Media::video_bytes(vec![1_u8; 8]))
        .with_asset_key("sha256:clip-truncated");

    let error = x
        .publish(&request)
        .expect_err("a truncated 201 is ambiguous");
    match error {
        XError::Unconfirmed { media_ids, .. } => {
            assert_eq!(media_ids, vec!["123".to_string()]);
        }
        other => panic!("wrong error: {other:?}"),
    }
}

// ── the classifier ─────────────────────────────────────────────────────────

#[test]
fn a_429_reports_the_reset_time_and_is_retryable() {
    let response = Response::new(429, r#"{"title":"Too Many Requests"}"#)
        .with_header("x-rate-limit-reset", "1780003600")
        .with_header("retry-after", "900");
    let mut x = publisher(vec![response]);

    let error = x
        .publish(&PublishRequest::text("acct-a", "one more"))
        .expect_err("429 must not be success");

    assert_eq!(error.code(), "X_RATE_LIMITED");
    assert_eq!(error.rate_limit_reset(), Some(1_780_003_600));
    assert!(error.retryable(), "a rate limit is the one automatic retry");
    assert!(matches!(
        error,
        XError::RateLimited {
            retry_after_seconds: Some(900),
            ..
        }
    ));
}

#[test]
fn a_401_is_needs_reauth_not_a_retry() {
    let mut x = publisher(vec![Response::new(401, "Unauthorized")]);

    let error = x
        .publish(&PublishRequest::text("acct-a", "hello"))
        .expect_err("401 must be an auth answer");

    assert_eq!(error.code(), "X_NEEDS_REAUTH");
    assert!(error.needs_reauth());
    assert!(!error.retryable());
}

#[test]
fn a_duplicate_rejection_is_reported_as_a_duplicate_not_success() {
    let body =
        r#"{"detail":"Forbidden","errors":[{"code":187,"message":"Status is a duplicate."}]}"#;
    let mut x = publisher(vec![Response::new(403, body)]);

    let error = x
        .publish(&PublishRequest::text("acct-a", "same text as last time"))
        .expect_err("X refused the duplicate");

    assert_eq!(error.code(), "X_DUPLICATE_POST");
    assert!(!error.retryable());
}

/// `H-02`: a 403 that merely mentions "duplicate" is not a duplicate post.
#[test]
fn a_generic_403_mentioning_duplicate_is_not_a_duplicate_post() {
    let body = r#"{"detail":"Forbidden","errors":[{"code":385,"message":"duplicate content policy violation"}]}"#;
    let mut x = publisher(vec![Response::new(403, body)]);

    let error = x
        .publish(&PublishRequest::text("acct-a", "hello"))
        .expect_err("a policy refusal is not a duplicate");

    assert_eq!(error.code(), "X_API_ERROR");
}

/// `H-07`: code 135 is clock skew, and it is not retryable.
#[test]
fn code_135_is_clock_skew() {
    let body = r#"{"errors":[{"code":135,"message":"Timestamp out of bounds"}]}"#;
    let mut x = publisher(vec![Response::new(401, body)]);

    let error = x
        .publish(&PublishRequest::text("acct-a", "hello"))
        .expect_err("a skewed clock is a hard stop");

    assert_eq!(error.code(), "X_CLOCK_SKEW");
    assert!(!error.retryable());
    assert!(error.needs_human());
}

#[test]
fn media_without_an_asset_key_fails_closed() {
    let mut x = publisher(vec![media_init()]);
    let request =
        PublishRequest::text("acct-a", "no key").with_media(Media::video_bytes(vec![9_u8]));

    let error = x.publish(&request).expect_err("media identity is required");

    assert_eq!(error.code(), "X_ASSET_KEY_REQUIRED");
    assert_eq!(x.into_transport().request_count(), 0);
}

// ── the shape registry ─────────────────────────────────────────────────────

/// The X 204 bug class, pinned.
///
/// The media upload's `append` step answers 204 with no body. A fake that
/// replayed `200 {"media_id": …}` there let the whole suite pass while the real
/// handler tried to parse an empty body and failed against live X. These tests
/// assert the contract from both ends: the bodyless success is accepted by the
/// real handler, and a bodyless success on a JSON endpoint is never reported as
/// a publish.
#[test]
fn a_bodyless_append_is_success_and_the_registry_says_so() {
    let media = Media::video_bytes(vec![1_u8; 32]);
    let mut x = publisher(vec![
        media_init(),
        append_no_content(),
        finalize_ready(),
        created("111"),
    ]);

    let request = PublishRequest::text("acct-a", "clip")
        .with_media(media)
        .with_asset_key("sha256:clip-bodyless");

    let published = x.publish(&request).expect("a 204 append must publish");
    assert_eq!(published.post_id, "111");

    let transport = x.into_transport();
    let append = transport
        .requests
        .iter()
        .find(|request| request.url.ends_with("/append"))
        .expect("the upload must append");
    let shape = xpst_provider_x::shapes::shape_for(append).expect("append is documented");
    assert_eq!(
        shape.body,
        xpst_provider::BodyShape::Empty,
        "append's documented success carries no body"
    );
    assert!(
        shape.success_statuses.contains(&204),
        "204 is the documented answer: {:?}",
        shape.success_statuses
    );
}

#[test]
fn a_bodyless_success_on_the_tweet_endpoint_is_not_a_publish() {
    // A 204 from create-post would mean X accepted nothing we can identify.
    // Reporting success anyway is the same class of lie as the append bug, so
    // the handler is driven directly, past the shape-validating fake.
    let mut x = XPublisher::new(
        RawTransport::new(vec![Response::new(204, "")]),
        credentials(),
    )
    .with_endpoints(Endpoints::new("https://api.test/2"));

    let error = x
        .publish(&PublishRequest::text("acct-a", "hello"))
        .expect_err("no post id means no post");

    // A bodyless 2xx on the post endpoint is unconfirmed, not a success.
    assert_eq!(error.code(), "X_POST_UNCONFIRMED");
}

#[test]
fn every_request_the_publisher_makes_has_a_documented_response_shape() {
    let media = Media::video_bytes(vec![9_u8; 16]);
    let mut x = publisher(vec![
        media_init(),
        append_no_content(),
        finalize_pending(),
        media_status("succeeded"),
        created("333"),
    ]);
    x.publish(
        &PublishRequest::text("acct-a", "clip")
            .with_media(media)
            .with_asset_key("sha256:clip-shapes"),
    )
    .expect("published");

    // M1.3 C4: the known-id readback + delete endpoints are documented
    // shapes too, so exercise them here as well.
    let mut x2 = publisher(vec![
        Response::new(200, r#"{"data":{"id":"333","text":"clip"}}"#),
        Response::new(200, r#"{"data":{"deleted":true}}"#),
    ]);
    assert_eq!(x2.readback_tweet("333"), xpst_provider_x::Readback::Found);
    assert_eq!(
        x2.delete_tweet("333"),
        xpst_provider_x::DeleteOutcome::Deleted {
            already_absent: false
        }
    );
    let transport2 = x2.into_transport();

    let transport = x.into_transport();
    assert!(!transport.requests.is_empty(), "nothing was sent");

    let mut seen = std::collections::BTreeSet::new();
    for request in transport.requests.iter().chain(transport2.requests.iter()) {
        let shape = xpst_provider_x::shapes::shape_for(request).unwrap_or_else(|| {
            panic!(
                "{} {} has no documented response shape",
                request.method, request.url
            )
        });
        seen.insert(shape.endpoint);
    }
    assert_eq!(
        seen.len(),
        xpst_provider_x::shapes::ENDPOINT_SHAPES.len(),
        "every documented endpoint must be exercised: seen {seen:?}"
    );
}
