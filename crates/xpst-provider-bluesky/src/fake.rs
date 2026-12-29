//! An in-memory [`BlueskyTransport`] for tests.
//!
//! It records every call it was asked to make and can be told to fail any single
//! operation with a specific [`TransportError`]. Posts it "writes" are stored, so
//! a test can publish, read back the same URI and then delete it and watch the
//! readback flip to `NotFound` — the whole lifecycle, no sockets.
//!
//! It ships in the crate rather than behind `#[cfg(test)]` because it is also
//! how a caller exercises its own integration against this adapter without
//! pointing anything at a live PDS.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;

use crate::transport::{
    AtUri, BlobRef, BlueskyTransport, CreatedRecord, PostDraft, PostRecordView, Session,
    TransportError,
};

/// The DID the fake logs in as.
pub const FAKE_DID: &str = "did:plc:xpstfakeaccount";
/// The handle the fake logs in as.
pub const FAKE_HANDLE: &str = "xpst-fake.example";

/// A real CIDv1 used for every blob the fake "uploads".
///
/// It has to be a genuine CID: the record builder in [`crate::atrium`] re-encodes
/// the reference the PDS returned, and a made-up string would fail that path
/// instead of exercising it.
pub const FAKE_BLOB_CID: &str = "bafkreibme22gw2h7y2h7tg2fhqotaqjucnbc24deqo72b6mkl2egezxhvy";

/// One recorded call, in the order it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// `com.atproto.server.createSession`.
    CreateSession {
        /// The identifier that was sent.
        identifier: String,
    },
    /// `com.atproto.repo.uploadBlob`.
    UploadBlob {
        /// The MIME type that was sent.
        mime: String,
        /// How many bytes were sent.
        bytes: usize,
    },
    /// `com.atproto.repo.createRecord` (strict: an existing `rkey` is a
    /// 400 `RecordAlreadyExists`, exactly as a real PDS answers).
    CreatePost {
        /// How many images the draft carried.
        images: usize,
        /// The record key the request named.
        rkey: String,
    },
    /// `com.atproto.repo.putRecord` (idempotent upsert at the `rkey`).
    PutPost {
        /// How many images the draft carried.
        images: usize,
        /// The record key the request named.
        rkey: String,
    },
    /// `com.atproto.server.refreshSession`.
    RefreshSession,
    /// `com.atproto.repo.getRecord`.
    GetPost {
        /// The URI that was asked about.
        uri: String,
    },
    /// `com.atproto.repo.deleteRecord`.
    DeletePost {
        /// The URI that was asked about.
        uri: String,
    },
}

impl Call {
    /// The NSID this call stands for, so a test can talk about protocol calls
    /// rather than about enum variants.
    pub fn nsid(&self) -> &'static str {
        match self {
            Self::CreateSession { .. } => "com.atproto.server.createSession",
            Self::RefreshSession => "com.atproto.server.refreshSession",
            Self::UploadBlob { .. } => "com.atproto.repo.uploadBlob",
            Self::CreatePost { .. } => "com.atproto.repo.createRecord",
            Self::PutPost { .. } => "com.atproto.repo.putRecord",
            Self::GetPost { .. } => "com.atproto.repo.getRecord",
            Self::DeletePost { .. } => "com.atproto.repo.deleteRecord",
        }
    }
}

struct FakeState {
    fail_session: Option<TransportError>,
    fail_refresh: Option<TransportError>,
    fail_upload_once: Option<TransportError>,
    fail_create_once: Option<TransportError>,
    fail_get_once: Option<TransportError>,
    fail_delete_once: Option<TransportError>,
    fail_upload: Option<TransportError>,
    fail_create: Option<TransportError>,
    lose_create_response: Option<TransportError>,
    fail_get: Option<TransportError>,
    fail_delete: Option<TransportError>,
    calls: Vec<Call>,
    uploads: Vec<(String, usize)>,
    drafts: Vec<PostDraft>,
    posts: BTreeMap<String, PostRecordView>,
    /// The draft stored at each URI, so the put-conflict fallback can
    /// verify a stored record against a retry's draft (`C-11`).
    records: BTreeMap<String, PostDraft>,
    /// When true, `putRecord` at an existing `rkey` answers the 400
    /// `RecordAlreadyExists` a strict custom PDS would send, and the
    /// transport's getRecord-verify fallback decides the outcome.
    put_conflict_on_existing: bool,
    duplicate_rkey_writes: usize,
    /// The error the last `create_session` answered with, so the adapter can
    /// tell a rejected credential from an expired session.
    last_session_error: Option<TransportError>,
}

impl FakeState {
    fn reset_errors(&mut self) {
        self.fail_session = None;
        self.fail_refresh = None;
        self.fail_upload_once = None;
        self.fail_create_once = None;
        self.fail_get_once = None;
        self.fail_delete_once = None;
        self.fail_upload = None;
        self.fail_create = None;
        self.lose_create_response = None;
        self.fail_get = None;
        self.fail_delete = None;
    }
}

/// A CID-shaped string derived from the record's bytes.
///
/// Real record CIDs are content-addressed: `prepareCreate` computes
/// `cidForCbor(encode(record))`. The fake does the same thing with a cheap fold
/// over the record's fields, so a retry that changes `createdAt` gets a different
/// CID for the same key — which is what the PDS would hand back — while staying
/// byte-stable for identical input.
fn content_cid(draft: &PostDraft) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in std::iter::once(draft.text.as_str())
        .chain(std::iter::once(draft.created_at.as_str()))
        .chain(std::iter::once(draft.rkey.as_str()))
    {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("bafyfake{hash:016x}")
}

/// A transport that answers from memory.
///
/// The state is behind an `Arc` so a clone is a second handle on the SAME
/// scripted PDS: the live path builds its adapter lazily (after the window and
/// after the plan), and a test that handed in a fake must still see the calls
/// that adapter made.
pub struct FakeTransport {
    state: std::sync::Arc<Mutex<FakeState>>,
}

impl Clone for FakeTransport {
    fn clone(&self) -> Self {
        Self {
            state: std::sync::Arc::clone(&self.state),
        }
    }
}

impl Default for FakeTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeTransport {
    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().expect("fake state lock poisoned")
    }

    /// A fake whose every operation succeeds and which starts with no records.
    pub fn new() -> Self {
        Self {
            state: std::sync::Arc::new(Mutex::new(FakeState {
                fail_session: None,
                fail_refresh: None,
                fail_upload_once: None,
                fail_create_once: None,
                fail_get_once: None,
                fail_delete_once: None,
                fail_upload: None,
                fail_create: None,
                lose_create_response: None,
                fail_get: None,
                fail_delete: None,
                calls: Vec::new(),
                uploads: Vec::new(),
                drafts: Vec::new(),
                posts: BTreeMap::new(),
                records: BTreeMap::new(),
                put_conflict_on_existing: false,
                duplicate_rkey_writes: 0,
                last_session_error: None,
            })),
        }
    }

    /// Make `createSession` fail with `error`.
    pub fn fail_session(&self, error: TransportError) -> &Self {
        self.state().fail_session = Some(error);
        self
    }

    /// Make `refreshSession` fail with `error`.
    pub fn fail_refresh(&self, error: TransportError) -> &Self {
        self.state().fail_refresh = Some(error);
        self
    }

    /// Make the NEXT `uploadBlob` fail once with `error`, then succeed.
    pub fn fail_upload_once(&self, error: TransportError) -> &Self {
        self.state().fail_upload_once = Some(error);
        self
    }

    /// Make the NEXT record write fail once with `error`, then succeed.
    pub fn fail_create_once(&self, error: TransportError) -> &Self {
        self.state().fail_create_once = Some(error);
        self
    }

    /// Make the NEXT `getRecord` fail once with `error`, then succeed.
    pub fn fail_get_once(&self, error: TransportError) -> &Self {
        self.state().fail_get_once = Some(error);
        self
    }

    /// Make the NEXT `deleteRecord` fail once with `error`, then succeed.
    pub fn fail_delete_once(&self, error: TransportError) -> &Self {
        self.state().fail_delete_once = Some(error);
        self
    }

    /// Make `uploadBlob` fail with `error`.
    pub fn fail_upload(&self, error: TransportError) -> &Self {
        self.state().fail_upload = Some(error);
        self
    }

    /// Make the record write (`putRecord`, and strict `createRecord`)
    /// fail with `error`, without writing anything.
    pub fn fail_create(&self, error: TransportError) -> &Self {
        self.state().fail_create = Some(error);
        self
    }

    /// Write the record, then fail with `error` — a request that landed and whose
    /// answer was lost.
    ///
    /// This is the case that cannot be told apart from [`Self::fail_create`] by a
    /// client, and the one that turns a retry into a second post unless the
    /// record key is deterministic.
    pub fn lose_create_response(&self, error: TransportError) -> &Self {
        self.state().lose_create_response = Some(error);
        self
    }

    /// Make `getRecord` fail with `error` for every URI.
    pub fn fail_get(&self, error: TransportError) -> &Self {
        self.state().fail_get = Some(error);
        self
    }

    /// Make `putRecord` at an already-existing `rkey` behave like a
    /// strict custom PDS: answer HTTP 400 `RecordAlreadyExists` without
    /// writing, so the caller's only path to success is the `C-11`
    /// fallback — read the record back and settle `Published` only when
    /// the stored content matches the retried draft.
    pub fn put_conflict_on_existing(&self, on: bool) -> &Self {
        self.state().put_conflict_on_existing = on;
        self
    }

    /// Make `deleteRecord` fail with `error`.
    pub fn fail_delete(&self, error: TransportError) -> &Self {
        self.state().fail_delete = Some(error);
        self
    }

    /// Clear every canned failure.
    pub fn clear_failures(&self) -> &Self {
        self.state().reset_errors();
        self
    }

    /// Pretend the account already holds this record.
    pub fn seed_post(&self, uri: &str) -> &Self {
        let parsed = AtUri::parse(uri).expect("seeded URI must be an AT-URI");
        self.state().posts.insert(
            parsed.to_uri(),
            PostRecordView {
                uri: parsed.to_uri(),
                cid: Some("bafyreiseeded".to_owned()),
                record_type: Some(crate::capabilities::POST_COLLECTION.to_owned()),
            },
        );
        self
    }

    /// Every call made so far, oldest first.
    pub fn calls(&self) -> Vec<Call> {
        self.state().calls.clone()
    }

    /// The number of calls made so far.
    pub fn call_count(&self) -> usize {
        self.state().calls.len()
    }

    /// Every blob upload, as `(mime, byte length)`.
    pub fn uploads(&self) -> Vec<(String, usize)> {
        self.state().uploads.clone()
    }

    /// Every record the fake is asked to write.
    pub fn drafts(&self) -> Vec<PostDraft> {
        self.state().drafts.clone()
    }

    /// How many records the fake is holding.
    ///
    /// The number that matters for a duplicate-post check: two publishes of the
    /// same content must leave this at one.
    pub fn record_count(&self) -> usize {
        self.state().posts.len()
    }

    /// How many record writes (`putRecord` upserts or strict
    /// `createRecord` attempts) named a record key that already existed.
    ///
    /// Non-zero means the retry really did re-send, so [`Self::record_count`]
    /// staying at one is evidence that the write is idempotent rather than
    /// evidence that the retry never happened.
    pub fn duplicate_rkey_writes(&self) -> usize {
        self.state().duplicate_rkey_writes
    }

    /// Whether the fake is currently holding this record.
    pub fn has_post(&self, uri: &str) -> bool {
        match AtUri::parse(uri) {
            Some(parsed) => self
                .state
                .lock()
                .expect("fake state lock poisoned")
                .posts
                .contains_key(&parsed.to_uri()),
            None => false,
        }
    }
}

/// Whether two drafts are the same record for the `C-11` fallback match:
/// text, images and facets. `createdAt` is regenerated on every attempt,
/// so it is deliberately not part of the match — a retry of the same post
/// carries a fresh timestamp and must still match the stored record.
fn same_record(a: &PostDraft, b: &PostDraft) -> bool {
    a.text == b.text && a.images == b.images && a.facets == b.facets
}

impl FakeTransport {
    /// Strict `com.atproto.repo.createRecord`, as a real PDS answers it:
    /// writing at an `rkey` that already exists fails with HTTP 400
    /// `RecordAlreadyExists` and changes nothing. This is NOT the
    /// provider's write path (that is the `putRecord` upsert,
    /// [`BlueskyTransport::put_post`]); it exists so a test can prove the
    /// fake diverges from an upsert exactly where the real PDS does, and
    /// that a same-`rkey` retry succeeds idempotently only via `putRecord`.
    pub async fn create_post_strict(
        &self,
        session: &Session,
        draft: &PostDraft,
    ) -> Result<CreatedRecord, TransportError> {
        let mut state = self.state();
        state.calls.push(Call::CreatePost {
            images: draft.images.len(),
            rkey: draft.rkey.clone(),
        });
        if let Some(error) = state.fail_create.clone() {
            return Err(error);
        }
        let uri = draft.at_uri(&session.did);
        if state.posts.contains_key(&uri) {
            state.duplicate_rkey_writes += 1;
            return Err(TransportError::Rejected {
                status: 400,
                detail: "createRecord answered HTTP 400 (RecordAlreadyExists: a record                          with this rkey already exists)"
                    .to_owned(),
            });
        }
        let cid = content_cid(draft);
        state.drafts.push(draft.clone());
        state.records.insert(uri.clone(), draft.clone());
        state.posts.insert(
            uri.clone(),
            PostRecordView {
                uri: uri.clone(),
                cid: Some(cid.clone()),
                record_type: Some(crate::capabilities::POST_COLLECTION.to_owned()),
            },
        );
        if let Some(error) = state.lose_create_response.clone() {
            return Err(error);
        }
        Ok(CreatedRecord {
            uri,
            cid,
            rkey: draft.rkey.clone(),
        })
    }
}

#[async_trait]
impl BlueskyTransport for FakeTransport {
    async fn create_session(
        &self,
        identifier: &str,
        _app_password: &str,
    ) -> Result<Session, TransportError> {
        let mut state = self.state();
        state.calls.push(Call::CreateSession {
            identifier: identifier.to_owned(),
        });
        match state.fail_session.clone() {
            Some(error) => {
                state.last_session_error = Some(error.clone());
                Err(error)
            }
            None => Ok(Session {
                did: FAKE_DID.to_owned(),
                handle: FAKE_HANDLE.to_owned(),
                access_jwt: "fake-access-jwt".to_owned(),
                refresh_jwt: Some("fake-refresh-jwt".to_owned()),
            }),
        }
    }

    async fn refresh_session(&self, _refresh_jwt: &str) -> Result<Session, TransportError> {
        let mut state = self.state();
        state.calls.push(Call::RefreshSession);
        if let Some(error) = state.fail_refresh.clone() {
            return Err(error);
        }
        Ok(Session {
            did: FAKE_DID.to_owned(),
            handle: FAKE_HANDLE.to_owned(),
            access_jwt: "fake-access-jwt-refreshed".to_owned(),
            refresh_jwt: Some("fake-refresh-jwt-2".to_owned()),
        })
    }

    async fn upload_blob(
        &self,
        _session: &Session,
        mime: &str,
        bytes: &[u8],
    ) -> Result<BlobRef, TransportError> {
        let mut state = self.state();
        state.calls.push(Call::UploadBlob {
            mime: mime.to_owned(),
            bytes: bytes.len(),
        });
        if let Some(error) = state.fail_upload_once.take() {
            return Err(error);
        }
        if let Some(error) = state.fail_upload.clone() {
            return Err(error);
        }
        state.uploads.push((mime.to_owned(), bytes.len()));
        Ok(BlobRef {
            cid: FAKE_BLOB_CID.to_owned(),
            mime: mime.to_owned(),
            size: bytes.len() as u64,
        })
    }

    async fn put_post(
        &self,
        session: &Session,
        draft: &PostDraft,
    ) -> Result<CreatedRecord, TransportError> {
        let mut state = self.state();
        state.calls.push(Call::PutPost {
            images: draft.images.len(),
            rkey: draft.rkey.clone(),
        });
        if let Some(error) = state.fail_create_once.take() {
            return Err(error);
        }
        if let Some(error) = state.fail_create.clone() {
            return Err(error);
        }

        // `com.atproto.repo.putRecord` is an upsert at the key it is given:
        // writing the same record again replaces the value at that MST
        // path instead of appending a second record or rejecting the
        // call. Because a record's CID is content-addressed, re-writing
        // the same content yields the same CID, so the retry is a no-op
        // rewrite — one record, not two. The fake reproduces that, and
        // counts the rewrites so a test can tell "the retry happened"
        // from "the retry appended".
        let uri = draft.at_uri(&session.did);
        let existed = state.posts.contains_key(&uri);
        if existed {
            state.duplicate_rkey_writes += 1;
        }
        if existed && state.put_conflict_on_existing {
            // A strict custom PDS answers the put with a 400 key conflict
            // (`C-11` defensive fallback): settle from the stored record.
            // The stored content matching the retried draft means this
            // retry IS that record — return it as published. A mismatch
            // means the key is held by a different post, and the 400
            // stands: never claim another record as this draft's.
            let stored = state.records.get(&uri).cloned();
            return match stored {
                Some(stored_draft) if same_record(&stored_draft, draft) => {
                    let view = state.posts.get(&uri).expect("stored post view");
                    Ok(CreatedRecord {
                        uri: uri.clone(),
                        cid: view
                            .cid
                            .clone()
                            .unwrap_or_else(|| content_cid(&stored_draft)),
                        rkey: draft.rkey.clone(),
                    })
                }
                _ => Err(TransportError::Rejected {
                    status: 400,
                    detail: "putRecord answered HTTP 400 (RecordAlreadyExists: a record                              with this rkey already exists)"
                        .to_owned(),
                }),
            };
        }
        let cid = content_cid(draft);
        state.drafts.push(draft.clone());
        state.records.insert(uri.clone(), draft.clone());
        state.posts.insert(
            uri.clone(),
            PostRecordView {
                uri: uri.clone(),
                cid: Some(cid.clone()),
                record_type: Some(crate::capabilities::POST_COLLECTION.to_owned()),
            },
        );

        if let Some(error) = state.lose_create_response.clone() {
            // The record is committed; the client never hears about it.
            return Err(error);
        }

        Ok(CreatedRecord {
            uri,
            cid,
            rkey: draft.rkey.clone(),
        })
    }

    async fn get_post(
        &self,
        _session: &Session,
        uri: &AtUri,
    ) -> Result<PostRecordView, TransportError> {
        let mut state = self.state();
        state.calls.push(Call::GetPost { uri: uri.to_uri() });
        if let Some(error) = state.fail_get_once.take() {
            return Err(error);
        }
        if let Some(error) = state.fail_get.clone() {
            return Err(error);
        }
        match state.posts.get(&uri.to_uri()) {
            Some(view) => Ok(view.clone()),
            None => Err(TransportError::NotFound {
                detail: format!("RecordNotFound: no record at {}", uri.to_uri()),
            }),
        }
    }

    async fn delete_post(&self, _session: &Session, uri: &AtUri) -> Result<(), TransportError> {
        let mut state = self.state();
        state.calls.push(Call::DeletePost { uri: uri.to_uri() });
        if let Some(error) = state.fail_delete_once.take() {
            return Err(error);
        }
        if let Some(error) = state.fail_delete.clone() {
            return Err(error);
        }
        state.records.remove(&uri.to_uri());
        match state.posts.remove(&uri.to_uri()) {
            Some(_) => Ok(()),
            None => Err(TransportError::NotFound {
                detail: format!("RecordNotFound: no record at {}", uri.to_uri()),
            }),
        }
    }

    fn last_session_error(&self) -> Option<TransportError> {
        self.state().last_session_error.clone()
    }
}
