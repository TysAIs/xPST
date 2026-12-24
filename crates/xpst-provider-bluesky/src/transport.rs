//! The transport seam.
//!
//! Everything this crate publishes goes through [`BlueskyTransport`]. The real
//! implementation ([`crate::atrium::AtriumTransport`]) speaks XRPC over HTTPS to
//! a PDS; the in-tree fake ([`crate::fake::FakeTransport`]) answers from memory
//! and records what it was asked to do. No test in this crate touches a socket.
//!
//! The trait deliberately carries *contract-level* types (a post draft, a blob
//! reference, an AT-URI) rather than the AT Protocol crate's generated lexicon
//! structs. That keeps the fake honest — it has to satisfy the same shape a real
//! PDS returns — and keeps a future second transport from being written against
//! one vendor's types.

use std::fmt;

use async_trait::async_trait;

/// A logged-in Bluesky session.
///
/// `Debug` redacts the access token: this value routinely ends up in a log line
/// and a session JWT is a bearer credential.
#[derive(Clone, PartialEq, Eq)]
pub struct Session {
    /// The account's DID — the repository every write targets.
    pub did: String,
    /// The account's handle, used to build a `bsky.app` post URL.
    pub handle: String,
    /// The access JWT sent as `Authorization: Bearer …`.
    pub access_jwt: String,
    /// The refresh JWT for `com.atproto.server.refreshSession` (`H-06`).
    ///
    /// Bearer-equivalent like the access token, so it is redacted in
    /// `Debug` and is `None` only for a session a transport built without
    /// one (the provider then falls back to a fresh `createSession`).
    pub refresh_jwt: Option<String>,
}

/// Raw rate-limit headers captured off a response BEFORE `atrium-api`
/// discards them (`C-09`, part-providers §4.2).
///
/// The XRPC error type carries no headers, so the live transport parks
/// these in a side channel at the HTTP seam and the classifier reads
/// them back when it builds a `RateLimited` error.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RateLimitMeta {
    /// `Retry-After`, already resolved to delta-seconds.
    pub retry_after_s: Option<u64>,
    /// `ratelimit-reset`: Unix epoch seconds when the window resets.
    pub reset_epoch_s: Option<u64>,
    /// `ratelimit-remaining`.
    pub remaining: Option<u64>,
    /// `ratelimit-limit`.
    pub limit: Option<u64>,
}

impl RateLimitMeta {
    /// The wait the PDS is asking for: the longer of the explicit
    /// `Retry-After` delta and the time until `ratelimit-reset`.
    #[must_use]
    pub fn retry_after_seconds(&self, now_unix: u64) -> Option<u64> {
        let from_reset = self
            .reset_epoch_s
            .map(|reset| reset.saturating_sub(now_unix));
        match (self.retry_after_s, from_reset) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("did", &self.did)
            .field("handle", &self.handle)
            .field("access_jwt", &"<redacted>")
            .field(
                "refresh_jwt",
                &self.refresh_jwt.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// A blob the PDS has already accepted, ready to be referenced from a record.
///
/// A record that points at a blob the PDS has not seen is a broken post, which
/// is why this type can only be produced by an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRef {
    /// Content identifier of the stored blob.
    pub cid: String,
    /// MIME type the blob was uploaded as.
    pub mime: String,
    /// Size in bytes.
    pub size: u64,
}

/// One image attached to a post, after its blob upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageAttachment {
    /// The uploaded blob.
    pub blob: BlobRef,
    /// Alt text. Required by the embed; an empty string is allowed but a
    /// non-empty one is the difference between a post a blind reader can use
    /// and one they cannot.
    pub alt: String,
    /// Pixel dimensions parsed from the image header at load time, when
    /// they could be parsed (§4.3.1). `None` omits `aspectRatio` rather
    /// than guessing.
    pub aspect_ratio: Option<AspectRatio>,
}

/// The credential-store key a persisted Bluesky session lives under
/// (`bluesky_session`, part-providers §4.2 fix 3).
pub const BLUESKY_SESSION_KEY: &str = "bluesky_session";

/// The persistence seam for a Bluesky session (part-providers §4.2 fix 3,
/// part-limits §2.2): a fresh process must reuse a stored session instead
/// of paying a `createSession` against the 30-per-5-minutes budget on
/// every run. The provider owns the (de)serialisation; the store only
/// moves the opaque string. Wired in `xpst-publish` to
/// `xpst-auth::CredentialStore` under [`BLUESKY_SESSION_KEY`].
pub trait SessionStore: Send + Sync {
    /// The stored session string, when one exists and is readable.
    fn load_session(&self) -> Option<String>;
    /// Persist the session string, replacing any previous one.
    fn save_session(&self, serialized: &str);
    /// Drop the stored session (the PDS rejected it).
    fn clear_session(&self);
}

impl Session {
    /// Serialise for a [`SessionStore`]. The tokens are the payload, so
    /// this string is bearer-equivalent and must only ever live inside
    /// an encrypted credential store.
    #[must_use]
    pub fn to_store_string(&self) -> String {
        serde_json::json!({
            "did": self.did,
            "handle": self.handle,
            "access_jwt": self.access_jwt,
            "refresh_jwt": self.refresh_jwt,
        })
        .to_string()
    }

    /// Parse a string written by [`Self::to_store_string`]; `None` for
    /// anything else, so a corrupt entry reads as "no stored session"
    /// and the caller falls back to one `createSession`.
    #[must_use]
    pub fn from_store_string(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        Some(Self {
            did: value.get("did")?.as_str()?.to_owned(),
            handle: value.get("handle")?.as_str()?.to_owned(),
            access_jwt: value.get("access_jwt")?.as_str()?.to_owned(),
            refresh_jwt: value
                .get("refresh_jwt")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// A hashtag facet (`app.bsky.richtext.facet#tag`), already offset in
/// UTF-8 bytes (§4.3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagFacet {
    /// Inclusive byte offset of the `#`.
    pub byte_start: usize,
    /// Exclusive byte offset just past the tag body.
    pub byte_end: usize,
    /// The tag body, without the `#`.
    pub tag: String,
}

/// An image's pixel dimensions, for the embed's `aspectRatio` (§4.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AspectRatio {
    /// Width in pixels (> 0).
    pub width: u32,
    /// Height in pixels (> 0).
    pub height: u32,
}

/// A link facet, already offset in UTF-8 bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkFacet {
    /// Inclusive byte offset.
    pub byte_start: usize,
    /// Exclusive byte offset.
    pub byte_end: usize,
    /// The URL the annotation points at.
    pub uri: String,
}

/// The record to write: an `app.bsky.feed.post`, stated as data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostDraft {
    /// Post text. May be empty when [`Self::images`] is not.
    pub text: String,
    /// RFC 3339 timestamp for `createdAt`.
    pub created_at: String,
    /// Images to embed, in display order.
    pub images: Vec<ImageAttachment>,
    /// Link annotations.
    pub facets: Vec<LinkFacet>,
    /// Hashtag annotations (§4.3.3).
    pub tag_facets: Vec<TagFacet>,
    /// The record key the write must use.
    ///
    /// Not optional on purpose. Left unset, the PDS generates a key, and a
    /// generated key is what turns a lost response into a duplicate post: the
    /// retry names a different record, so there is nothing to read back and the
    /// only way forward is to write again. Supplying a key derived from the
    /// content ([`crate::rkey::tid_from_parts`]) makes the retry address the
    /// record the first attempt may already have written.
    pub rkey: String,
}

impl PostDraft {
    /// The AT-URI this draft would create in `did`'s repository.
    ///
    /// Known before the request is sent, which is exactly why it can be reported
    /// as a candidate id when the answer never arrives.
    pub fn at_uri(&self, did: &str) -> String {
        format!(
            "at://{did}/{}/{}",
            crate::capabilities::POST_COLLECTION,
            self.rkey
        )
    }
}

/// What the PDS said after it wrote the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedRecord {
    /// `at://<did>/app.bsky.feed.post/<rkey>`.
    pub uri: String,
    /// Content identifier of the new record.
    pub cid: String,
    /// The record key, which is also the id in a `bsky.app` post URL.
    pub rkey: String,
}

/// A record the PDS confirmed it is holding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostRecordView {
    /// The record's AT-URI.
    pub uri: String,
    /// Content identifier, when the PDS returned one.
    pub cid: Option<String>,
    /// The record's `$type`, when the returned value carried one.
    pub record_type: Option<String>,
}

/// An AT-URI, split into the parts `com.atproto.repo.*` calls need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtUri {
    /// Repository: a DID or a handle.
    pub repo: String,
    /// The collection NSID, e.g. `app.bsky.feed.post`.
    pub collection: String,
    /// The record key.
    pub rkey: String,
}

impl AtUri {
    /// Parse `at://<repo>/<collection>/<rkey>`.
    ///
    /// Returns `None` for anything that is not an AT-URI — a `bsky.app` web URL,
    /// a bare rkey, or a URI with no record key. Callers must treat that as
    /// "cannot be asked", never as "does not exist".
    pub fn parse(uri: &str) -> Option<Self> {
        let rest = uri.strip_prefix("at://")?;
        let (repo, path) = rest.split_once('/')?;
        if repo.is_empty() {
            return None;
        }
        let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let (collection, rkey) = match segments.as_slice() {
            [collection, rkey, ..] => (*collection, *rkey),
            [rkey] => (crate::capabilities::POST_COLLECTION, *rkey),
            [] => return None,
        };
        Some(Self {
            repo: repo.to_owned(),
            collection: collection.to_owned(),
            rkey: rkey.to_owned(),
        })
    }

    /// The canonical string form.
    pub fn to_uri(&self) -> String {
        format!("at://{}/{}/{}", self.repo, self.collection, self.rkey)
    }
}

/// A transport failure, classified by what a caller can do about it.
///
/// The classification matters more than the text: `CredentialsRejected` and
/// `Unauthorized` become `needs_reauth`, retryable classes become `retryable:
/// true`, and everything else is a terminal rejection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// The PDS refused the handle/app password pair.
    #[error("credentials rejected: {detail}")]
    CredentialsRejected {
        /// The PDS's own error name and message.
        detail: String,
    },
    /// The session token is no longer accepted.
    #[error("session invalid: {detail}")]
    Unauthorized {
        /// The PDS's own error name and message.
        detail: String,
    },
    /// The PDS asked us to slow down.
    #[error("rate limited: {detail}")]
    RateLimited {
        /// Seconds the PDS asked for, when it said.
        retry_after_s: Option<u64>,
        /// The PDS's own error name and message.
        detail: String,
    },
    /// The account itself is suspended or taken down (`AccountTakedown` /
    /// `AccountDeactivated`, `M-05`): permanent, never retried, and not a
    /// credential problem a fresh app password can fix.
    #[error("account suspended: {detail}")]
    AccountSuspended {
        /// The PDS's own error name and message.
        detail: String,
    },
    /// The record is not there.
    #[error("not found: {detail}")]
    NotFound {
        /// What was not found.
        detail: String,
    },
    /// The PDS failed on its side.
    #[error("upstream error: {detail}")]
    Upstream {
        /// HTTP status.
        status: u16,
        /// The PDS's own error name and message.
        detail: String,
    },
    /// The request was rejected and retrying it unchanged will not help.
    #[error("rejected: {detail}")]
    Rejected {
        /// HTTP status.
        status: u16,
        /// The PDS's own error name and message.
        detail: String,
    },
    /// The request never reached the PDS, or its answer never came back.
    #[error("transport failure: {detail}")]
    Network {
        /// What went wrong.
        detail: String,
    },
    /// The exchange could not be framed at all: a request this adapter could not
    /// encode, or a response it could not decode. Nothing was published.
    #[error("protocol error: {detail}")]
    Protocol {
        /// What could not be encoded or decoded.
        detail: String,
    },
}

impl TransportError {
    /// Whether sending the identical request again could succeed.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Upstream { .. } | Self::Network { .. } => true,
            Self::CredentialsRejected { .. }
            | Self::Unauthorized { .. }
            | Self::AccountSuspended { .. }
            | Self::NotFound { .. }
            | Self::Rejected { .. }
            | Self::Protocol { .. } => false,
        }
    }

    /// Whether the fix is a human re-authenticating.
    pub fn needs_reauth(&self) -> bool {
        matches!(
            self,
            Self::CredentialsRejected { .. } | Self::Unauthorized { .. }
        )
    }

    /// Whether the platform may have accepted the request even though it did not
    /// give a usable answer.
    ///
    /// Two classes qualify and they are not the same failure:
    ///
    /// * [`Self::Network`] — the request may have been written and the answer
    ///   lost. Whether it was written is unknowable from here.
    /// * [`Self::Upstream`] — the PDS answered with a server error, which is the
    ///   one answer that says "my state is uncertain": a 5xx can be emitted after
    ///   the commit was persisted.
    ///
    /// Everything else is a definite answer. `RateLimited` and a rejected
    /// credential are decided before the write; `Rejected` and `Protocol` mean no
    /// committed record was produced by this call. Note what is deliberately
    /// missing: there is no error class meaning "definitely not written" for a
    /// network failure, because the client cannot observe that.
    pub fn may_have_been_written(&self) -> bool {
        matches!(self, Self::Network { .. } | Self::Upstream { .. })
    }

    /// The human-readable half, without the variant's own prefix.
    pub fn detail(&self) -> &str {
        match self {
            Self::CredentialsRejected { detail }
            | Self::Unauthorized { detail }
            | Self::AccountSuspended { detail }
            | Self::RateLimited { detail, .. }
            | Self::NotFound { detail }
            | Self::Upstream { detail, .. }
            | Self::Rejected { detail, .. }
            | Self::Network { detail }
            | Self::Protocol { detail } => detail,
        }
    }
}

impl TransportError {
    /// Whether this failure is an `ExpiredToken` answer (`H-06`): the one
    /// auth failure a single `refreshSession` → `createSession` recovery
    /// may retry. `InvalidToken` at the *operation* level is not retried
    /// here — it is the recovery path's own failure signal.
    #[must_use]
    pub fn is_expired_token(&self) -> bool {
        matches!(self, Self::Unauthorized { detail } if detail.contains("ExpiredToken"))
    }
}

/// The five operations this adapter needs from a Bluesky endpoint.
///
/// An implementation may be a real PDS client or an in-memory double; neither
/// the provider nor its tests can tell the difference.
#[async_trait]
pub trait BlueskyTransport: Send + Sync {
    /// Exchange a handle/app password pair for a session.
    async fn create_session(
        &self,
        identifier: &str,
        app_password: &str,
    ) -> Result<Session, TransportError>;

    /// Exchange a refresh JWT for a fresh session
    /// (`com.atproto.server.refreshSession`, `H-06`).
    ///
    /// The default refuses: a transport that cannot refresh forces the
    /// provider's fallback (one fresh `createSession`), never a loop.
    async fn refresh_session(&self, _refresh_jwt: &str) -> Result<Session, TransportError> {
        Err(TransportError::Protocol {
            detail: "this transport does not implement refreshSession".to_owned(),
        })
    }

    /// Upload one image blob and return the reference the record will hold.
    async fn upload_blob(
        &self,
        session: &Session,
        mime: &str,
        bytes: &[u8],
    ) -> Result<BlobRef, TransportError>;

    /// Write one `app.bsky.feed.post` record idempotently (`C-11`).
    ///
    /// The write is `com.atproto.repo.putRecord` addressed at the draft's
    /// client-chosen `rkey`: an upsert, so re-sending the same draft after
    /// a lost response rewrites the same record instead of failing with a
    /// duplicate-key error or appending a second post. (The strict
    /// `createRecord` operation is NOT this trait's write path: on a real
    /// PDS it answers HTTP 400 `RecordAlreadyExists` when the `rkey`
    /// already exists.) If an endpoint still answers a put with that 400
    /// conflict, the implementation must read the record back and return
    /// the existing record only when the stored content matches the draft
    /// (text, images and facets; `createdAt` is regenerated per attempt
    /// and is not part of the match).
    async fn put_post(
        &self,
        session: &Session,
        draft: &PostDraft,
    ) -> Result<CreatedRecord, TransportError>;

    /// Read a record back. [`TransportError::NotFound`] is a real answer.
    async fn get_post(
        &self,
        session: &Session,
        uri: &AtUri,
    ) -> Result<PostRecordView, TransportError>;

    /// Delete a record. Succeeds when the record is gone.
    async fn delete_post(&self, session: &Session, uri: &AtUri) -> Result<(), TransportError>;

    /// The error the last `create_session` answered with, if it failed.
    ///
    /// `create_session` returns the same `TransportError` it was given, so the
    /// class is already known at the call site — but the *shipped* uploader
    /// distinguishes a rejected credential (`BLUESKY_AUTH_FAILED`, its own
    /// sentence) from a session that expired mid-post (`BLUESKY_POST_FAILED:
    /// HTTP 401`), and both arrive as `needs_reauth`. This is how the adapter
    /// asks which one happened without re-classifying the text.
    ///
    /// The default answers `None`, so a transport that does not track it keeps
    /// the conservative reading (a re-auth, worded by `publish`).
    fn last_session_error(&self) -> Option<TransportError> {
        None
    }
}
