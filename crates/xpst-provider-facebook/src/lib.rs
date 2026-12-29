//! Facebook Page publishing (M4): the Meta Pages Graph API, Page-scoped.
//!
//! Facebook is a **Page-scoped** destination. The Graph API publishes as a Page
//! — personal profiles have no publishing API at all — so this crate implements
//! the two-step protocol the Python reference (`src/xpst/platforms/facebook.py`)
//! uses, against a [`Transport`] seam:
//!
//! 1. a user access token obtained through Facebook Login for Business
//!    (`pages_show_list` + `pages_manage_posts`) discovers the Pages the account
//!    administers via `GET /me/accounts`;
//! 2. one Page is selected, and that Page's **Page access token** is what every
//!    publish call uses.
//!
//! Every publish call targets `/{page_id}/...`; the personal-profile endpoints
//! (`/me/feed`) are never used. The decisions worth stating up front:
//!
//! * **Transport is a seam, and it is async.** [`Transport`] is implemented by
//!   the engine ([`http::HttpTransport`], a thin mapping over `reqwest` that
//!   sends exactly one request per call) and by the tests, which use a recording
//!   adapter so nothing here opens a socket. It is async because a video upload
//!   is a multi-megabyte multipart body: a blocking send cannot be cancelled by
//!   `SIGINT`, a graceful shutdown or a `tokio::time::timeout`.
//! * **Page-scoped refusal, never a personal profile.** Missing Page id or Page
//!   token is `FACEBOOK_NOT_CONFIGURED`; a requested Page id that is not among
//!   the administered Pages is `FACEBOOK_PAGE_NOT_FOUND`; several Pages with no
//!   id chosen is `FACEBOOK_PAGE_REQUIRED` — xPST never guesses and never falls
//!   back to a personal profile. A token that administers no Pages is
//!   `FACEBOOK_PAGE_REQUIRED` too.
//! * **Every answer is classified.** A login wall is an HTML 200, a throttle is
//!   sometimes only a numeric code (`4`/`17`/`32`/`613`), and `190`/`102`/`10`/
//!   `200`/`803` each have their own stable token — collapsing those into
//!   "failed" is how a user re-authenticates to fix a rate limit. See
//!   [`classify`]. The `Retry-After` header is carried into the error text the
//!   cooldown parses.
//! * **A lost publish answer is `Unconfirmed`.** The Graph API has no
//!   idempotency key and no container to poll, so a publish POST that was
//!   written and whose answer was lost may have created the post. That is
//!   [`PublishError::Unconfirmed`], naming the Page whose feed settles it, and
//!   [`Publisher::reconcile`] reads the Page's feed back *before* anything is
//!   retried.
//! * **Only `video` is declared.** The Python manifest's `content: ("video",)`
//!   and the content contract's `declared: &[Video]` are the contract. The photo
//!   and text publisher methods exist on this crate, but they are not declared
//!   in the content contract — declaring a content type the engine cannot
//!   publish is exactly the gap that contract exists to prevent.
//! * **Limits come from the shared tables.** Caption 63,206 characters
//!   (`MAX_CAPTION_LENGTH`), video ≤ 4 h and ≤ 10 GiB (`xpst_core::envelope`),
//!   Page list requests bounded at 10 (`MAX_PAGE_LIST_REQUESTS`). Each constant
//!   carries its source next to it.
//!
//! Out of scope for this crate: OAuth (the login flow), the CLI, and anything
//! that publishes for real. It produces requests and interprets answers; it does
//! not run a session. Wiring the adapter into `xpst-publish` is the successor
//! card.

pub mod capability;
pub mod classify;
pub mod error;
#[cfg(feature = "live-http")]
pub mod http;
pub mod limits;
pub mod media;
pub mod publish;
pub mod transport;

pub use capability::{declaration, provider_capabilities, CapabilityDeclaration, MediaRequirement};
pub use classify::{classify as classify_response, ResponseOutcome};
pub use error::{PublishError, Refusal, Stage};
#[cfg(feature = "live-http")]
pub use http::HttpTransport;
pub use media::{MediaMeasurements, MediaSource};
pub use publish::{
    public_page_listing, select_page, Credentials, Endpoints, Page, PageIdentity, PagePost,
    PublicPage, PublishReceipt, Publisher, GRAPH_API_BASE, GRAPH_API_VERSION, GRAPH_VIDEO_API_BASE,
};
pub use transport::{
    HttpRequest, HttpResponse, Method, MultipartFile, Transport, TransportError, TransportErrorKind,
};

// The shared vocabulary for the ambiguous outcome, re-exported so a caller does
// not have to name a second crate to describe what it got back.
pub use xpst_provider::{
    Candidate, CandidateKind, Operation, Platform, Reconciliation, Unconfirmed,
};
