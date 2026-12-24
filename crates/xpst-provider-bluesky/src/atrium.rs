//! The real transport: XRPC over HTTPS, using the approved AT Protocol crate.
//!
//! `atrium-api` (MIT, MSRV 1.85 — below this workspace's floor) generates
//! the `com.atproto.*` request/response types and their error enums from the
//! published lexicons. This module supplies the only thing it does not: an
//! [`atrium_api::xrpc::XrpcClient`] over `reqwest` with rustls, so there is no
//! OpenSSL anywhere in the graph.
//!
//! What it adds on top of the generated types:
//!
//! * the `$type` discriminator on the post record (a record without it is not a
//!   post as far as the PDS is concerned);
//! * the real MIME type on `uploadBlob`, which the generated helper sends as
//!   `*/*`;
//! * status- and error-name-based classification, so `RecordNotFound` becomes
//!   [`TransportError::NotFound`] instead of a generic HTTP failure and a
//!   rejected password becomes `needs_reauth` instead of a retry loop.
//!
//! Nothing here is exercised by this crate's test suite — the crate's contract is
//! tested against the fake. This path is deliberately kept thin so that the code
//! a live smoke test would exercise is the code you can read in one screen.

use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use atrium_api::app::bsky::embed::images;
use atrium_api::app::bsky::feed::post::{RecordData, RecordEmbedRefs};
use atrium_api::app::bsky::richtext::facet::{ByteSliceData, LinkData, MainFeaturesItem, TagData};
use atrium_api::client::AtpServiceClient;
use atrium_api::com::atproto::repo::{delete_record, get_record, put_record, upload_blob};
use atrium_api::com::atproto::server::create_session;
use atrium_api::types::string::{AtIdentifier, Did, Handle, Nsid, RecordKey};
use atrium_api::types::{BlobRef as AtBlobRef, Object, TypedBlobRef, Union, Unknown};
use atrium_api::xrpc::error::{Error as XrpcErrorType, XrpcError, XrpcErrorKind};
use atrium_api::xrpc::types::AuthorizationToken;
use atrium_api::xrpc::{
    http, HttpClient, InputDataOrBytes, OutputDataOrBytes, XrpcClient, XrpcRequest,
};
use xpst_provider::http::{
    redact_text, ClientConfig, HttpAdapter, HttpMethod, PreparedRequest, ReqwestAdapter,
};

use crate::capabilities::POST_COLLECTION;
use crate::transport::{
    AtUri, BlobRef, BlueskyTransport, CreatedRecord, PostDraft, PostRecordView, RateLimitMeta,
    Session, TransportError,
};

/// The default service entryway.
pub const DEFAULT_SERVICE: &str = "https://bsky.social";

/// Normalise a configured service into `scheme://host` with no trailing slash.
///
/// A self-hosted PDS or any other entryway is expressed by configuring a
/// different host, not by a different code path.
pub fn normalize_service(service: &str) -> String {
    let trimmed = service.trim();
    if trimmed.is_empty() {
        return DEFAULT_SERVICE.to_owned();
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    with_scheme.trim_end_matches('/').to_owned()
}

/// A real AT Protocol transport pointed at one service.
///
/// Generic over the adapter that performs the exchange. Production uses
/// [`ReqwestAdapter`]; the tests use a recording adapter, which is how the XRPC
/// request mapping (method, URL, `Authorization`, body) is proven without a
/// socket.
pub struct AtriumTransport<A: HttpAdapter = ReqwestAdapter> {
    service: String,
    adapter: A,
    /// The error the last `create_session` answered with, so the adapter can
    /// tell a rejected credential (`BLUESKY_AUTH_FAILED`) from a session that
    /// expired mid-post (`BLUESKY_POST_FAILED: HTTP 401`). Both arrive as
    /// `needs_reauth`; only the first is the uploader's own auth sentence.
    last_session_error: std::sync::Mutex<Option<TransportError>>,
    /// The last response's raw rate-limit headers (`C-09`): `atrium-api`
    /// discards headers on error, so `HttpXrpc` parks them here and
    /// `classify`'s 429 result is completed from this side channel.
    rate_limit: std::sync::Arc<std::sync::Mutex<Option<RateLimitMeta>>>,
}

impl<A: HttpAdapter + Clone> Clone for AtriumTransport<A> {
    /// A second handle on the same service and client.
    fn clone(&self) -> Self {
        Self {
            service: self.service.clone(),
            adapter: self.adapter.clone(),
            last_session_error: std::sync::Mutex::new(
                self.last_session_error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone(),
            ),
            rate_limit: std::sync::Arc::clone(&self.rate_limit),
        }
    }
}

impl AtriumTransport<ReqwestAdapter> {
    /// A transport for `service` (e.g. `https://bsky.social` or `bsky.social`).
    ///
    /// Fails only when the TLS/HTTP stack cannot be initialised, which is a
    /// process-level problem rather than a request-level one.
    pub fn new(service: &str) -> Result<Self, TransportError> {
        Self::with_config(service, &ClientConfig::for_destination())
    }

    /// A transport for `service` with an adjusted client policy.
    pub fn with_config(service: &str, config: &ClientConfig) -> Result<Self, TransportError> {
        let adapter = ReqwestAdapter::new(config).map_err(|failure| TransportError::Network {
            detail: failure.to_string(),
        })?;
        Ok(Self::with_adapter(service, adapter))
    }
}

impl<A: HttpAdapter + Sync> AtriumTransport<A> {
    /// A transport for `service` over `adapter`.
    pub fn with_adapter(service: &str, adapter: A) -> Self {
        Self {
            service: normalize_service(service),
            adapter,
            last_session_error: std::sync::Mutex::new(None),
            rate_limit: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// The normalised service this transport talks to.
    pub fn service(&self) -> &str {
        &self.service
    }

    /// Borrow the adapter, so a test can read what was sent.
    pub fn adapter(&self) -> &A {
        &self.adapter
    }

    fn xrpc(&self, session: Option<&Session>) -> HttpXrpc<&A> {
        HttpXrpc {
            adapter: &self.adapter,
            base: self.service.clone(),
            rate_limit: std::sync::Arc::clone(&self.rate_limit),
            token: session.map(|session| session.access_jwt.clone()),
        }
    }

    fn client(&self, session: Option<&Session>) -> AtpServiceClient<HttpXrpc<&A>> {
        AtpServiceClient::new(self.xrpc(session))
    }

    /// Complete a 429 classification from the captured headers
    /// (`C-09`): `retry_after_s = max(Retry-After, reset - now)`.
    fn apply_rate_limit(&self, error: TransportError) -> TransportError {
        if let TransportError::RateLimited {
            retry_after_s: None,
            detail,
        } = error
        {
            let meta = *self
                .rate_limit
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(meta) = meta {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                return TransportError::RateLimited {
                    retry_after_s: meta.retry_after_seconds(now),
                    detail,
                };
            }
            return TransportError::RateLimited {
                retry_after_s: None,
                detail,
            };
        }
        error
    }

    /// The `C-11` fallback read: fetch the record at the draft's `rkey`
    /// and return it as the write's result when the stored content
    /// matches the draft. The match is on text, embed and facets —
    /// `createdAt` is regenerated on every attempt, so it cannot be part
    /// of the match or a genuine retry would never settle. Any read
    /// failure or mismatch answers `None`, and the caller keeps the
    /// original conflict error.
    async fn get_matching_record(
        &self,
        session: &Session,
        draft: &PostDraft,
    ) -> Option<CreatedRecord> {
        let uri = AtUri {
            repo: session.did.clone(),
            collection: POST_COLLECTION.to_owned(),
            rkey: draft.rkey.clone(),
        };
        let parameters = get_record::ParametersData {
            repo: identifier(&uri.repo).ok()?,
            collection: nsid(&uri.collection).ok()?,
            rkey: RecordKey::new(uri.rkey.clone()).ok()?,
            cid: None,
        };
        let output = self
            .client(Some(session))
            .service
            .com
            .atproto
            .repo
            .get_record(parameters.into())
            .await
            .ok()?;
        let stored = serde_json::to_value(&output.value).ok()?;
        let expected = serde_json::to_value(record_unknown(draft).ok()?).ok()?;
        let matches = ["$type", "text", "embed", "facets"]
            .iter()
            .all(|field| stored.get(field) == expected.get(field));
        if !matches {
            return None;
        }
        Some(CreatedRecord {
            uri: output.uri.clone(),
            cid: output.cid.as_ref().map(|cid| cid.as_ref().to_string())?,
            rkey: draft.rkey.clone(),
        })
    }
}

/// One XRPC exchange, performed by an [`HttpAdapter`].
struct HttpXrpc<A> {
    adapter: A,
    base: String,
    /// Side channel for raw rate-limit headers (`C-09`), shared with
    /// the owning transport: filled on EVERY response, read back by
    /// the transport when an error classifies as 429.
    rate_limit: std::sync::Arc<std::sync::Mutex<Option<RateLimitMeta>>>,
    /// The bearer token for this exchange, when the call needs authentication.
    ///
    /// Never rendered: this struct has no `Debug`, and the token is used only to
    /// build the request header.
    token: Option<String>,
}

impl<A: HttpAdapter + Send + Sync> HttpClient for HttpXrpc<A> {
    async fn send_http(
        &self,
        request: http::Request<Vec<u8>>,
    ) -> Result<http::Response<Vec<u8>>, Box<dyn std::error::Error + Send + Sync + 'static>> {
        let (parts, body) = request.into_parts();
        let method = match parts.method.as_str() {
            "GET" => HttpMethod::Get,
            "POST" => HttpMethod::Post,
            "PUT" => HttpMethod::Put,
            "DELETE" => HttpMethod::Delete,
            other => {
                return Err(Box::new(TransportError::Protocol {
                    detail: format!("XRPC sent an unsupported method {other}"),
                }))
            }
        };
        let mut prepared = PreparedRequest {
            method,
            url: parts.uri.to_string(),
            headers: Vec::new(),
            body,
        };
        for (name, value) in &parts.headers {
            prepared
                .headers
                .push((name.as_str().to_owned(), value_to_string(value)));
        }
        let answer = self.adapter.execute(prepared).await?;
        // Capture the raw rate-limit headers NOW (`C-09`): once this
        // response is handed to atrium-api, an error answer loses its
        // headers and a 429 becomes a wait with no number.
        {
            let mut meta = RateLimitMeta::default();
            let mut seen = false;
            for (name, value) in &answer.headers {
                match name.to_ascii_lowercase().as_str() {
                    "retry-after" => {
                        if let Some(parsed) = xpst_provider::http::RetryAfter::parse(value) {
                            meta.retry_after_s =
                                Some(parsed.delay(std::time::SystemTime::now()).as_secs());
                            seen = true;
                        }
                    }
                    "ratelimit-reset" => {
                        meta.reset_epoch_s = value.trim().parse().ok();
                        seen = seen || meta.reset_epoch_s.is_some();
                    }
                    "ratelimit-remaining" => {
                        meta.remaining = value.trim().parse().ok();
                        seen = seen || meta.remaining.is_some();
                    }
                    "ratelimit-limit" => {
                        meta.limit = value.trim().parse().ok();
                        seen = seen || meta.limit.is_some();
                    }
                    _ => {}
                }
            }
            if seen {
                *self
                    .rate_limit
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(meta);
            }
        }
        let mut out =
            http::Response::builder().status(http::StatusCode::from_u16(answer.status).map_err(
                |error| TransportError::Protocol {
                    detail: format!("the adapter returned an invalid status: {error}"),
                },
            )?);
        for (name, value) in &answer.headers {
            out = out.header(name.as_str(), value.as_str());
        }
        Ok(out.body(answer.body)?)
    }
}

/// Render a header value without assuming it is UTF-8.
fn value_to_string(value: &http::HeaderValue) -> String {
    String::from_utf8_lossy(value.as_bytes()).into_owned()
}

impl<A: HttpAdapter + Send + Sync> XrpcClient for HttpXrpc<A> {
    fn base_uri(&self) -> String {
        self.base.clone()
    }

    async fn authorization_token(&self, _is_refresh: bool) -> Option<AuthorizationToken> {
        self.token
            .as_ref()
            .map(|token| AuthorizationToken::Bearer(token.clone()))
    }
}

#[async_trait]
impl<A: HttpAdapter + Send + Sync> BlueskyTransport for AtriumTransport<A> {
    async fn create_session(
        &self,
        identifier: &str,
        app_password: &str,
    ) -> Result<Session, TransportError> {
        let input = create_session::InputData {
            identifier: identifier.to_owned(),
            password: app_password.to_owned(),
            allow_takendown: None,
            auth_factor_token: None,
        };
        let output = self
            .client(None)
            .service
            .com
            .atproto
            .server
            .create_session(input.into())
            .await
            .map_err(|error| {
                let error = self.apply_rate_limit(classify(error, "createSession"));
                *self
                    .last_session_error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.clone());
                error
            })?;
        Ok(Session {
            did: output.did.as_str().to_owned(),
            handle: output.handle.as_str().to_owned(),
            access_jwt: output.access_jwt.clone(),
            refresh_jwt: Some(output.refresh_jwt.clone()),
        })
    }

    async fn refresh_session(&self, refresh_jwt: &str) -> Result<Session, TransportError> {
        // `refreshSession` authenticates with the REFRESH token:
        // atrium-api asks the XrpcClient for the token with
        // `is_refresh == true`, and HttpXrpc serves the one token it
        // was built with — so this exchange is built around the
        // refresh JWT, not a session.
        let xrpc = HttpXrpc {
            adapter: &self.adapter,
            base: self.service.clone(),
            rate_limit: std::sync::Arc::clone(&self.rate_limit),
            token: Some(refresh_jwt.to_owned()),
        };
        let output = AtpServiceClient::new(xrpc)
            .service
            .com
            .atproto
            .server
            .refresh_session()
            .await
            .map_err(|error| self.apply_rate_limit(classify(error, "refreshSession")))?;
        Ok(Session {
            did: output.did.as_str().to_owned(),
            handle: output.handle.as_str().to_owned(),
            access_jwt: output.access_jwt.clone(),
            refresh_jwt: Some(output.refresh_jwt.clone()),
        })
    }

    async fn upload_blob(
        &self,
        session: &Session,
        mime: &str,
        bytes: &[u8],
    ) -> Result<BlobRef, TransportError> {
        // The generated helper hard-codes `Content-Type: */*`; the PDS gets the
        // real MIME type from here instead.
        let response = self
            .xrpc(Some(session))
            .send_xrpc::<(), Vec<u8>, upload_blob::Output, upload_blob::Error>(&XrpcRequest {
                method: http::Method::POST,
                nsid: upload_blob::NSID.into(),
                parameters: None,
                input: Some(InputDataOrBytes::Bytes(bytes.to_vec())),
                encoding: Some(mime.to_owned()),
            })
            .await
            .map_err(|error| self.apply_rate_limit(classify(error, "uploadBlob")))?;
        match response {
            OutputDataOrBytes::Data(output) => blob_ref(output.blob.clone()),
            OutputDataOrBytes::Bytes(_) => Err(TransportError::Protocol {
                detail: "uploadBlob answered with a body that is not JSON".to_owned(),
            }),
        }
    }

    async fn put_post(
        &self,
        session: &Session,
        draft: &PostDraft,
    ) -> Result<CreatedRecord, TransportError> {
        // The key is supplied, never generated. A generated key hides which
        // record a lost response would have written, which is the difference
        // between a reconciliable outcome and a duplicate post.
        //
        // The write is `com.atproto.repo.putRecord` (`C-11`): AT Protocol's
        // idempotent upsert for a client-chosen `rkey`. The strict
        // `createRecord` this used before answers HTTP 400
        // `RecordAlreadyExists` when the key already exists on a real PDS,
        // which is exactly what a crash-resume or lost-response retry hits.
        let rkey =
            RecordKey::new(draft.rkey.clone()).map_err(|error| TransportError::Protocol {
                detail: format!("invalid record key {:?}: {error}", draft.rkey),
            })?;
        let input = put_record::InputData {
            collection: nsid(POST_COLLECTION)?,
            record: record_unknown(draft)?,
            repo: identifier(&session.did)?,
            rkey,
            swap_commit: None,
            swap_record: None,
            validate: Some(true),
        };
        let client = self.client(Some(session));
        let output = match client
            .service
            .com
            .atproto
            .repo
            .put_record(input.into())
            .await
        {
            Ok(output) => output,
            Err(error) => {
                let classified = self.apply_rate_limit(classify(error, "putRecord"));
                // Defensive fallback (`C-11`): a custom PDS may still
                // answer a put at an existing key with a 400 key conflict.
                // Settle from the stored record instead of failing the
                // retry: read it back and return it only when its content
                // matches this draft. A mismatch means the key is held by
                // a different post, and the original 400 stands.
                if is_record_conflict(&classified) {
                    if let Some(created) = self.get_matching_record(session, draft).await {
                        return Ok(created);
                    }
                }
                return Err(classified);
            }
        };
        Ok(CreatedRecord {
            uri: output.uri.clone(),
            cid: output.cid.as_ref().to_string(),
            rkey: output.uri.rsplit('/').next().unwrap_or_default().to_owned(),
        })
    }

    async fn get_post(
        &self,
        session: &Session,
        uri: &AtUri,
    ) -> Result<PostRecordView, TransportError> {
        let parameters = get_record::ParametersData {
            repo: identifier(&uri.repo)?,
            collection: nsid(&uri.collection)?,
            rkey: RecordKey::new(uri.rkey.clone()).map_err(|error| TransportError::Protocol {
                detail: format!("invalid record key {:?}: {error}", uri.rkey),
            })?,
            cid: None,
        };
        let output = self
            .client(Some(session))
            .service
            .com
            .atproto
            .repo
            .get_record(parameters.into())
            .await
            .map_err(|error| self.apply_rate_limit(classify(error, "getRecord")))?;
        let record_type = serde_json::to_value(&output.value).ok().and_then(|value| {
            value
                .get("$type")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        });
        Ok(PostRecordView {
            uri: output.uri.clone(),
            cid: output.cid.as_ref().map(|cid| cid.as_ref().to_string()),
            record_type,
        })
    }

    async fn delete_post(&self, session: &Session, uri: &AtUri) -> Result<(), TransportError> {
        let input = delete_record::InputData {
            repo: identifier(&uri.repo)?,
            collection: nsid(&uri.collection)?,
            rkey: RecordKey::new(uri.rkey.clone()).map_err(|error| TransportError::Protocol {
                detail: format!("invalid record key {:?}: {error}", uri.rkey),
            })?,
            swap_commit: None,
            swap_record: None,
        };
        self.client(Some(session))
            .service
            .com
            .atproto
            .repo
            .delete_record(input.into())
            .await
            .map_err(|error| self.apply_rate_limit(classify(error, "deleteRecord")))?;
        Ok(())
    }

    fn last_session_error(&self) -> Option<TransportError> {
        self.last_session_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// The `app.bsky.feed.post` record, with its `$type`, as the value
/// `putRecord` needs.
fn record_unknown(draft: &PostDraft) -> Result<Unknown, TransportError> {
    let mut record = RecordData {
        created_at: atrium_api::types::string::Datetime::from_str(&draft.created_at).map_err(
            |error| TransportError::Protocol {
                detail: format!("invalid createdAt {:?}: {error}", draft.created_at),
            },
        )?,
        embed: None,
        entities: None,
        facets: None,
        labels: None,
        langs: None,
        reply: None,
        tags: None,
        text: draft.text.clone(),
    };
    if !draft.facets.is_empty() || !draft.tag_facets.is_empty() {
        let mut facets: Vec<Object<atrium_api::app::bsky::richtext::facet::MainData>> =
            Vec::with_capacity(draft.facets.len() + draft.tag_facets.len());
        for facet in &draft.facets {
            facets.push(Object::from(
                atrium_api::app::bsky::richtext::facet::MainData {
                    features: vec![Union::Refs(MainFeaturesItem::Link(Box::new(Object::from(
                        LinkData {
                            uri: facet.uri.clone(),
                        },
                    ))))],
                    index: Object::from(ByteSliceData {
                        byte_start: facet.byte_start,
                        byte_end: facet.byte_end,
                    }),
                },
            ));
        }
        for facet in &draft.tag_facets {
            facets.push(Object::from(
                atrium_api::app::bsky::richtext::facet::MainData {
                    features: vec![Union::Refs(MainFeaturesItem::Tag(Box::new(Object::from(
                        TagData {
                            tag: facet.tag.clone(),
                        },
                    ))))],
                    index: Object::from(ByteSliceData {
                        byte_start: facet.byte_start,
                        byte_end: facet.byte_end,
                    }),
                },
            ));
        }
        // The record orders facets by byte range, links and tags together.
        facets.sort_by_key(|facet| facet.data.index.data.byte_start);
        record.facets = Some(facets);
    }
    if !draft.images.is_empty() {
        let mut items = Vec::with_capacity(draft.images.len());
        for attachment in &draft.images {
            let cid = atrium_api::types::string::Cid::from_str(&attachment.blob.cid).map_err(
                |error| TransportError::Protocol {
                    detail: format!(
                        "the upload returned a CID this client cannot re-use ({}): {error}",
                        attachment.blob.cid
                    ),
                },
            )?;
            items.push(Object::from(images::ImageData {
                alt: attachment.alt.clone(),
                aspect_ratio: attachment.aspect_ratio.and_then(|ratio| {
                    Some(Object::from(
                        atrium_api::app::bsky::embed::defs::AspectRatioData {
                            width: std::num::NonZeroU64::new(u64::from(ratio.width))?,
                            height: std::num::NonZeroU64::new(u64::from(ratio.height))?,
                        },
                    ))
                }),
                image: AtBlobRef::Typed(TypedBlobRef::Blob(atrium_api::types::Blob {
                    r#ref: atrium_api::types::CidLink(*cid.as_ref()),
                    mime_type: attachment.blob.mime.clone(),
                    size: usize::try_from(attachment.blob.size).map_err(|_| {
                        TransportError::Protocol {
                            detail: format!(
                                "blob size {} does not fit this platform's usize",
                                attachment.blob.size
                            ),
                        }
                    })?,
                })),
            }));
        }
        record.embed = Some(Union::Refs(RecordEmbedRefs::AppBskyEmbedImagesMain(
            Box::new(Object::from(images::MainData { images: items })),
        )));
    }

    let mut value = serde_json::to_value(&record).map_err(|error| TransportError::Protocol {
        detail: format!("could not encode the post record: {error}"),
    })?;
    if let Some(map) = value.as_object_mut() {
        map.insert(
            "$type".to_owned(),
            serde_json::Value::String(POST_COLLECTION.to_owned()),
        );
    }
    serde_json::from_value(value).map_err(|error| TransportError::Protocol {
        detail: format!("could not build an AT Protocol record: {error}"),
    })
}

fn blob_ref(blob: AtBlobRef) -> Result<BlobRef, TransportError> {
    match blob {
        AtBlobRef::Typed(TypedBlobRef::Blob(blob)) => Ok(BlobRef {
            cid: blob.r#ref.0.to_string(),
            mime: blob.mime_type.clone(),
            size: blob.size as u64,
        }),
        AtBlobRef::Untyped(_) => Err(TransportError::Protocol {
            detail: "uploadBlob returned a legacy untyped blob reference".to_owned(),
        }),
    }
}

fn nsid(value: &str) -> Result<Nsid, TransportError> {
    Nsid::new(value.to_owned()).map_err(|error| TransportError::Protocol {
        detail: format!("invalid NSID {value:?}: {error}"),
    })
}

fn identifier(value: &str) -> Result<AtIdentifier, TransportError> {
    if value.starts_with("did:") {
        return Did::new(value.to_owned())
            .map(AtIdentifier::Did)
            .map_err(|error| TransportError::Protocol {
                detail: format!("invalid DID {value:?}: {error}"),
            });
    }
    Handle::new(value.to_owned())
        .map(AtIdentifier::Handle)
        .map_err(|error| TransportError::Protocol {
            detail: format!("invalid handle {value:?}: {error}"),
        })
}

/// Whether a classified failure is the HTTP 400 duplicate-`rkey` conflict
/// a strict PDS answers a write at an existing key with (`C-11`).
fn is_record_conflict(error: &TransportError) -> bool {
    matches!(error, TransportError::Rejected { status: 400, detail }
        if detail.contains("RecordAlreadyExists"))
}

/// Names the PDS uses when a credential, rather than a request, is the problem.
const AUTH_ERROR_NAMES: [&str; 6] = [
    "AuthenticationRequired",
    "InvalidIdentifier",
    "InvalidPassword",
    "InvalidToken",
    "ExpiredToken",
    // `M-05`: the remedy is a dedicated app password, which the
    // provider words from this name; the class is needs-reauth.
    "AuthFactorTokenRequired",
];

/// Turn an XRPC failure into the class a caller has to act on.
fn classify<E>(error: XrpcErrorType<E>, action: &str) -> TransportError
where
    E: fmt::Debug + fmt::Display,
{
    match error {
        XrpcErrorType::XrpcResponse(XrpcError { status, error }) => {
            let (name, message) = error_name(error);
            let detail = if name.is_empty() {
                format!("{action} answered HTTP {}", status.as_u16())
            } else {
                format!(
                    "{action} answered HTTP {} ({name}: {message})",
                    status.as_u16()
                )
            };
            // The PDS's own message is echoed into our report, so a URL it
            // happens to contain goes through the same redaction as ours.
            let detail = redact_text(&detail);
            let code = status.as_u16();
            // `M-05`: a taken-down or deactivated account is a
            // permanent suspension, never a retry and never a
            // credential problem.
            if name == "AccountTakedown" || name == "AccountDeactivated" {
                return TransportError::AccountSuspended { detail };
            }
            if code == 401 || AUTH_ERROR_NAMES.contains(&name.as_str()) {
                return TransportError::Unauthorized { detail };
            }
            if code == 429 {
                return TransportError::RateLimited {
                    retry_after_s: None,
                    detail,
                };
            }
            if code == 400 && (name == "RecordNotFound" || name == "CouldNotFindRecord") {
                return TransportError::NotFound { detail };
            }
            // A bare HTTP 404 is the same fact stated without an error
            // name (`H-15`): the record is not there. Without this arm a
            // 404 on `getRecord`/`deleteRecord` fell through to
            // `Rejected`, and a delete of an already-gone post settled
            // unconfirmed instead of deleted.
            if code == 404 {
                return TransportError::NotFound { detail };
            }
            if status.is_server_error() {
                return TransportError::Upstream {
                    status: code,
                    detail,
                };
            }
            TransportError::Rejected {
                status: code,
                detail,
            }
        }
        XrpcErrorType::Authentication(header) => TransportError::Unauthorized {
            detail: redact_text(&format!("{action} was not authorised: {header:?}")),
        },
        XrpcErrorType::HttpClient(source) => TransportError::Network {
            detail: redact_text(&format!("{action} could not be sent: {source}")),
        },
        other => TransportError::Network {
            detail: redact_text(&format!("{action} did not complete: {other}")),
        },
    }
}

fn error_name<E>(error: Option<XrpcErrorKind<E>>) -> (String, String)
where
    E: fmt::Display,
{
    match error {
        Some(XrpcErrorKind::Undefined(body)) => (
            body.error.clone().unwrap_or_default(),
            body.message.clone().unwrap_or_default(),
        ),
        Some(XrpcErrorKind::Custom(error)) => (error.to_string(), String::new()),
        None => (String::new(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{ImageAttachment, LinkFacet};

    fn draft() -> PostDraft {
        PostDraft {
            text: "hi https://example.com".to_owned(),
            created_at: "2026-11-17T12:00:00.000Z".to_owned(),
            images: vec![ImageAttachment {
                blob: BlobRef {
                    cid: crate::fake::FAKE_BLOB_CID.to_owned(),
                    mime: "image/png".to_owned(),
                    size: 42,
                },
                alt: "alt".to_owned(),
                aspect_ratio: None,
            }],
            facets: vec![LinkFacet {
                byte_start: 3,
                byte_end: 22,
                uri: "https://example.com".to_owned(),
            }],
            tag_facets: Vec::new(),
            rkey: "3jzfcijpj2z2a".to_owned(),
        }
    }

    /// The post record is the one thing this adapter cannot get wrong: the PDS
    /// rejects a record that is not lexicon-shaped, and a record without
    /// `$type` is not a post at all. This asserts the encoded record, not a
    /// response.
    #[test]
    fn the_post_record_is_a_typed_bsky_post_with_facets_and_images() {
        let value = serde_json::to_value(record_unknown(&draft()).expect("record encodes"))
            .expect("record serialises");

        assert_eq!(value["$type"], serde_json::json!("app.bsky.feed.post"));
        assert_eq!(value["text"], serde_json::json!("hi https://example.com"));
        assert_eq!(
            value["createdAt"],
            serde_json::json!("2026-11-17T12:00:00.000Z")
        );
        assert_eq!(
            value["facets"][0]["features"][0]["$type"],
            serde_json::json!("app.bsky.richtext.facet#link")
        );
        assert_eq!(
            value["facets"][0]["features"][0]["uri"],
            serde_json::json!("https://example.com")
        );
        assert_eq!(
            value["facets"][0]["index"]["byteStart"],
            serde_json::json!(3)
        );
        assert_eq!(
            value["facets"][0]["index"]["byteEnd"],
            serde_json::json!(22)
        );
        assert_eq!(
            value["embed"]["$type"],
            serde_json::json!("app.bsky.embed.images")
        );
        assert_eq!(value["embed"]["images"][0]["alt"], serde_json::json!("alt"));
        assert_eq!(
            value["embed"]["images"][0]["image"]["$type"],
            serde_json::json!("blob")
        );
        assert_eq!(
            value["embed"]["images"][0]["image"]["mimeType"],
            serde_json::json!("image/png")
        );
        assert_eq!(
            value["embed"]["images"][0]["image"]["size"],
            serde_json::json!(42)
        );
    }

    #[test]
    fn a_text_only_record_has_no_embed() {
        let mut draft = draft();
        draft.images.clear();
        draft.facets.clear();

        let value = serde_json::to_value(record_unknown(&draft).expect("record encodes"))
            .expect("record serialises");

        assert!(value.get("embed").is_none());
        assert!(value.get("facets").is_none());
    }

    #[test]
    fn a_malformed_timestamp_is_a_protocol_error_not_a_missing_field() {
        let mut draft = draft();
        draft.created_at = "yesterday".to_owned();

        let error = record_unknown(&draft).expect_err("a bad createdAt must not be published");
        assert!(
            matches!(error, TransportError::Protocol { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn an_http_404_classifies_as_not_found() {
        let error: XrpcErrorType<String> = XrpcErrorType::XrpcResponse(XrpcError {
            status: http::StatusCode::NOT_FOUND,
            error: None,
        });
        let classified = classify(error, "deleteRecord");
        assert!(
            matches!(classified, TransportError::NotFound { .. }),
            "{classified:?}"
        );
    }

    #[test]
    fn a_record_already_exists_400_is_the_c11_conflict() {
        let conflict = TransportError::Rejected {
            status: 400,
            detail: "putRecord answered HTTP 400 (RecordAlreadyExists: record exists)".to_owned(),
        };
        assert!(is_record_conflict(&conflict));
        let other = TransportError::Rejected {
            status: 400,
            detail: "putRecord answered HTTP 400 (InvalidRequest: bad record)".to_owned(),
        };
        assert!(!is_record_conflict(&other));
    }

    #[test]
    fn dids_and_handles_are_told_apart() {
        assert!(matches!(
            identifier("did:plc:abc").expect("did"),
            AtIdentifier::Did(_)
        ));
        assert!(matches!(
            identifier("bot.example").expect("handle"),
            AtIdentifier::Handle(_)
        ));
        assert!(identifier("not a handle").is_err());
    }
}
