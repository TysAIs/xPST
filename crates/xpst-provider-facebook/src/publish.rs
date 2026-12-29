//! The Page-scoped Graph API sequence: discover → select → publish → delete.
//!
//! Facebook is a **Page-scoped** destination. The Graph API publishes as a Page
//! — personal profiles have no publishing API at all — so the sequence is two
//! steps:
//!
//! 1. a user access token obtained through Facebook Login for Business
//!    (`pages_show_list` + `pages_manage_posts`) discovers the Pages the account
//!    administers via `GET /me/accounts`;
//! 2. one Page is selected, and that Page's **Page access token** is what every
//!    publish call uses.
//!
//! Every publish call targets `/{page_id}/...`; the personal-profile endpoints
//! (`/me/feed`) are never used.
//!
//! # The endpoints
//!
//! * `GET /me/accounts?fields=id,name,category,tasks,link,access_token&limit=100`
//!   — Page discovery with each Page's access token; follows `paging.next`
//!   bounded at [`limits::MAX_PAGE_LIST_REQUESTS`]. No Pages is
//!   `FACEBOOK_PAGE_REQUIRED`: personal profiles are never a fallback.
//! * `GET /{page-id}?fields=id,name,category,link,username,followers_count` —
//!   identity/health; a returned id that differs from the configured Page id is
//!   [`PublishError::PageMismatch`].
//! * `POST /{page-id}/videos` (video host) — multipart `source` for a local file
//!   or `file_url` for an http(s) URL; `description` = the caption truncated to
//!   [`limits::MAX_CAPTION_LENGTH`]; `published=true`; optional `title`.
//! * `POST /{page-id}/photos` — multipart `source` or `url`; `caption`;
//!   `published`.
//! * `POST /{page-id}/feed` — `message`, optional `link`.
//! * `DELETE /{post-id}` — hard delete (the Graph API has no soft hide here).
//!
//! # A lost publish answer is `Unconfirmed`
//!
//! The Graph API has no idempotency key and no container to poll, so a publish
//! POST that was written and whose answer was lost may have created the post.
//! That is [`PublishError::Unconfirmed`], naming the Page whose feed settles it,
//! and [`Publisher::reconcile`] reads the Page's feed back *before* anything is
//! retried. A 5xx, a truncated 2xx or a 2xx without an id are the same shape: the
//! post may exist and the id was lost.

use std::fmt;

use serde_json::Value;
use xpst_provider::contract::{DeleteReport, ReconcileOutcome};
use xpst_provider::{Candidate, CandidateKind, Operation, Platform, Reconciliation, Unconfirmed};

use crate::classify::{self, head};
use crate::error::{PublishError, Refusal, Stage};
use crate::limits;
use crate::media::{MediaMeasurements, MediaSource};
use crate::transport::{HttpRequest, MultipartFile, Transport};

/// The Graph API version every URL in this crate is built from.
///
/// Mirrors `src/xpst/utils/graph_api.py::GRAPH_API_VERSION` so the two engines
/// cannot disagree about which version they call. Meta removes a version about
/// two years after release, so this is one line and one test to bump, never a
/// literal scattered through the code.
pub const GRAPH_API_VERSION: &str = "v26.0";

/// The plain Graph read/write host.
///
/// Mirrors `src/xpst/utils/graph_api.py::GRAPH_API_HOST`.
pub const GRAPH_API_BASE: &str = "https://graph.facebook.com";

/// The video upload host (separate host, same `/<version>/` segment).
///
/// Mirrors `src/xpst/utils/graph_api.py::GRAPH_VIDEO_API_HOST`.
pub const GRAPH_VIDEO_API_BASE: &str = "https://graph-video.facebook.com";

/// Where the Graph endpoints live. Injectable so a test — or a later redirect
/// through a proxy — never has to rewrite URLs by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// `https://graph.facebook.com/v26.0`.
    pub graph: String,
    /// `https://graph-video.facebook.com/v26.0`.
    pub video: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            graph: format!("{GRAPH_API_BASE}/{GRAPH_API_VERSION}"),
            video: format!("{GRAPH_VIDEO_API_BASE}/{GRAPH_API_VERSION}"),
        }
    }
}

/// What the caller must already have: the Page id and that Page's access token.
///
/// `Debug` is hand-written (`H-07`): the token is a bearer credential, and a
/// derived `Debug` prints it into every log line, panic message and test failure
/// that formats a `Credentials`.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub page_id: String,
    pub page_access_token: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("page_id", &self.page_id)
            .field("page_access_token", &"<redacted>")
            .finish()
    }
}

impl Credentials {
    pub fn new(page_id: impl Into<String>, page_access_token: impl Into<String>) -> Self {
        Self {
            page_id: page_id.into(),
            page_access_token: page_access_token.into(),
        }
    }

    /// Whether both halves are present, so a caller can refuse before dialling.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.page_id.trim().is_empty() && !self.page_access_token.trim().is_empty()
    }
}

/// One Facebook Page an account administers (with its Page access token).
///
/// `Debug` is hand-written: the Page token is a credential.
#[derive(Clone, PartialEq, Eq)]
pub struct Page {
    pub id: String,
    pub name: String,
    pub access_token: String,
    pub category: String,
    pub link: String,
    pub tasks: Vec<String>,
}

impl fmt::Debug for Page {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Page")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("access_token", &"<redacted>")
            .field("category", &self.category)
            .field("link", &self.link)
            .field("tasks", &self.tasks)
            .finish()
    }
}

impl Page {
    /// Whether the token carries a task that permits publishing to the Page.
    ///
    /// `tasks` is only present on `/me/accounts` results for user tokens; an
    /// empty list means "not reported", not "cannot publish".
    #[must_use]
    pub fn can_publish(&self) -> bool {
        if self.tasks.is_empty() {
            return true;
        }
        self.tasks.iter().any(|task| {
            matches!(
                task.to_ascii_uppercase().as_str(),
                "MANAGE" | "CREATE_CONTENT" | "MODERATE"
            )
        })
    }

    /// Build a Page from one `/me/accounts` entry.
    #[must_use]
    pub fn from_graph(payload: &Value) -> Self {
        let tasks = payload
            .get("tasks")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|task| task.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            id: string_or_empty(payload, "id"),
            name: string_or_empty(payload, "name"),
            access_token: string_or_empty(payload, "access_token"),
            category: string_or_empty(payload, "category"),
            link: string_or_empty(payload, "link"),
            tasks,
        }
    }

    /// A secret-free representation (never the Page token).
    #[must_use]
    pub fn to_public(&self) -> PublicPage {
        PublicPage {
            id: self.id.clone(),
            name: self.name.clone(),
            category: self.category.clone(),
            link: self.link.clone(),
            tasks: self.tasks.clone(),
            can_publish: self.can_publish(),
            has_page_token: !self.access_token.is_empty(),
        }
    }
}

/// A Page listing with no credential in it, for CLI JSON output and evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicPage {
    pub id: String,
    pub name: String,
    pub category: String,
    pub link: String,
    pub tasks: Vec<String>,
    pub can_publish: bool,
    pub has_page_token: bool,
}

/// A secret-free Page listing (used by CLI JSON output and evidence).
#[must_use]
pub fn public_page_listing(pages: &[Page]) -> Vec<PublicPage> {
    pages.iter().map(Page::to_public).collect()
}

/// Pick the Page to publish as, or explain precisely why none can be used.
///
/// * `pages` — Pages returned by [`Publisher::list_pages`].
/// * `page_id` — explicit Page id requested by the user (config/CLI/env).
///
/// # Errors
///
/// * `FACEBOOK_PAGE_NOT_FOUND` — `page_id` was given but is not in `pages`.
/// * `FACEBOOK_PAGE_REQUIRED` — no Pages at all, or several with no id given.
///   xPST never guesses and never falls back to a personal profile.
pub fn select_page<'a>(pages: &'a [Page], page_id: Option<&str>) -> Result<&'a Page, Refusal> {
    if pages.is_empty() {
        return Err(Refusal::new(
            "FACEBOOK_PAGE_REQUIRED",
            "FACEBOOK_PAGE_REQUIRED: no Facebook Page is available to publish as. Personal \
             profiles have no publishing API.",
        ));
    }
    if let Some(page_id) = page_id.filter(|id| !id.is_empty()) {
        if let Some(page) = pages.iter().find(|page| page.id == page_id) {
            return Ok(page);
        }
        let listing = page_listing(pages);
        return Err(Refusal::new(
            "FACEBOOK_PAGE_NOT_FOUND",
            format!(
                "FACEBOOK_PAGE_NOT_FOUND: no administered Page with id {page_id}. Pages available \
                 to this token: {listing}. A Page access token is required — xPST never publishes \
                 as a personal profile."
            ),
        ));
    }
    if pages.len() == 1 {
        return Ok(&pages[0]);
    }
    let listing = page_listing(pages);
    Err(Refusal::new(
        "FACEBOOK_PAGE_REQUIRED",
        format!(
            "FACEBOOK_PAGE_REQUIRED: this account administers {} Pages ({listing}); pass the Page \
             id to choose one. xPST never guesses and never falls back to a personal profile.",
            pages.len()
        ),
    ))
}

fn page_listing(pages: &[Page]) -> String {
    if pages.is_empty() {
        return "none".to_string();
    }
    pages
        .iter()
        .map(|page| format!("{} ({})", page.id, page.name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The Page identity, from `GET /<page-id>?fields=id,name,category,link,username,followers_count`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageIdentity {
    pub id: String,
    pub name: String,
    pub category: Option<String>,
    pub link: Option<String>,
    pub username: Option<String>,
    pub followers_count: Option<u64>,
}

/// What the caller wants published to the Page.
#[derive(Debug, Clone, PartialEq)]
pub enum PagePost {
    /// A video: multipart `source` (local file) or `file_url` (public URL).
    Video {
        source: MediaSource,
        measurements: MediaMeasurements,
        caption: String,
        title: Option<String>,
    },
    /// A photo: multipart `source` (local file) or `url` (public URL).
    Photo {
        source: MediaSource,
        caption: String,
    },
    /// A text post: `message`, optional `link`.
    Text {
        message: String,
        link: Option<String>,
    },
}

impl PagePost {
    /// The caption or message this post carries.
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Video { caption, .. } | Self::Photo { caption, .. } => caption,
            Self::Text { message, .. } => message,
        }
    }

    /// The media source, when the post has media.
    #[must_use]
    pub fn source(&self) -> Option<&MediaSource> {
        match self {
            Self::Video { source, .. } | Self::Photo { source, .. } => Some(source),
            Self::Text { .. } => None,
        }
    }
}

/// What a successful publish produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReceipt {
    /// The id the Graph API returned (`id` for video/text, `post_id` or `id`
    /// for a photo). This is what [`Publisher::delete`] takes.
    pub post_id: String,
    /// The public URL: `https://www.facebook.com/{page_id}/videos/{video_id}`
    /// for a video, `https://www.facebook.com/{post_id}` otherwise.
    pub post_url: String,
    /// `video`, `image` or `text` — the Python connector's `content_type`.
    pub content_type: &'static str,
}

/// The sequence itself.
///
/// Holds shared references, so one publisher can be used from several tasks and
/// every method takes `&self`. The transport is `&'a` rather than owned because
/// the caller (an adapter) owns it and may reuse it.
pub struct Publisher<'a, T: Transport> {
    transport: &'a T,
    credentials: &'a Credentials,
    endpoints: Endpoints,
}

impl<'a, T: Transport> Publisher<'a, T> {
    pub fn new(transport: &'a T, credentials: &'a Credentials) -> Self {
        Self {
            transport,
            credentials,
            endpoints: Endpoints::default(),
        }
    }

    #[must_use]
    pub fn with_endpoints(mut self, endpoints: Endpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// Everything that can be decided without a request.
    ///
    /// Public so the preflight surfaces can answer "would this publish?" with the
    /// same code path the publisher uses. A `Refusal` here guarantees no request
    /// was made.
    pub fn preflight(&self, post: &PagePost) -> Result<(), Refusal> {
        if !self.credentials.is_complete() {
            return Err(Self::not_configured());
        }
        match post {
            PagePost::Video {
                source,
                measurements,
                ..
            } => {
                if let Some(refusal) = limits::media_missing_violation(source) {
                    return Err(refusal);
                }
                if let Some(refusal) = limits::public_url_violation(source) {
                    return Err(refusal);
                }
                if let Some(refusal) = limits::video_violation(source.local_path(), measurements) {
                    return Err(refusal);
                }
                Ok(())
            }
            PagePost::Photo { source, .. } => {
                if let Some(refusal) = limits::media_missing_violation(source) {
                    return Err(refusal);
                }
                if let Some(refusal) = limits::public_url_violation(source) {
                    return Err(refusal);
                }
                Ok(())
            }
            PagePost::Text { .. } => Ok(()),
        }
    }

    /// Publish, refusing locally when the request cannot succeed.
    pub async fn publish(&self, post: PagePost) -> Result<PublishReceipt, PublishError> {
        self.preflight(&post)?;
        match &post {
            PagePost::Video {
                source,
                caption,
                title,
                ..
            } => self.publish_video(source, caption, title.as_deref()).await,
            PagePost::Photo { source, caption } => self.publish_photo(source, caption).await,
            PagePost::Text { message, link } => self.publish_text(message, link.as_deref()).await,
        }
    }

    /// `GET /me/accounts` — enumerate the Pages a user token administers.
    ///
    /// Follows `paging.next` up to [`limits::MAX_PAGE_LIST_REQUESTS`] requests.
    /// The result is the raw Page list *including* each Page's access token —
    /// callers must not log or serialise it without [`Page::to_public`].
    ///
    /// # Errors
    ///
    /// * `FACEBOOK_NOT_CONFIGURED` — no user token was given.
    /// * `FACEBOOK_PAGE_REQUIRED` — the token administers no Pages.
    pub async fn list_pages(&self, user_token: &str) -> Result<Vec<Page>, PublishError> {
        if user_token.trim().is_empty() {
            return Err(Refusal::new(
                "FACEBOOK_NOT_CONFIGURED",
                "FACEBOOK_NOT_CONFIGURED: a user access token is required to list Pages.",
            )
            .into());
        }

        let mut pages: Vec<Page> = Vec::new();
        let mut next_url: Option<String> = None;
        for _ in 0..limits::MAX_PAGE_LIST_REQUESTS {
            let request = match &next_url {
                // `paging.next` is a complete URL Meta built; it is followed
                // verbatim, exactly as the Python reference does, so a cursor
                // that is already percent-encoded is never encoded twice.
                Some(url) => HttpRequest::get(url.clone(), Vec::new()),
                None => HttpRequest::get(
                    format!("{}/me/accounts", self.endpoints.graph),
                    vec![
                        ("fields".to_string(), limits::ME_ACCOUNTS_FIELDS.to_string()),
                        ("limit".to_string(), "100".to_string()),
                        ("access_token".to_string(), user_token.to_string()),
                    ],
                ),
            };
            let value = self.send_json(Stage::ListPages, request).await?;

            if let Some(entries) = value.get("data").and_then(Value::as_array) {
                for entry in entries {
                    if !string_or_empty(entry, "id").is_empty() {
                        pages.push(Page::from_graph(entry));
                    }
                }
            }

            next_url = value
                .get("paging")
                .and_then(|paging| paging.get("next"))
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
                .map(ToString::to_string);
            if next_url.is_none() {
                break;
            }
        }

        if pages.is_empty() {
            return Err(Refusal::new(
                "FACEBOOK_PAGE_REQUIRED",
                "FACEBOOK_PAGE_REQUIRED: this token administers no Facebook Pages. Publishing is \
                 Page-scoped — personal profiles have no publishing API, so xPST cannot post as a \
                 personal profile. Create a Page you administer (or ask for access to one), grant \
                 the app pages_show_list, and run `xpst auth facebook` again.",
            )
            .into());
        }
        Ok(pages)
    }

    /// The refusal for a missing Page id or Page token — one sentence shared by
    /// every entry point, so `preflight`, `identity`, `delete` and `reconcile`
    /// all refuse identically *before* anything is dialled.
    fn not_configured() -> Refusal {
        Refusal::new(
            "FACEBOOK_NOT_CONFIGURED",
            "FACEBOOK_NOT_CONFIGURED: a Facebook Page id and Page access token are required. \
             Run `xpst auth facebook` (BYO Meta app, Facebook Login for Business).",
        )
    }

    /// `GET /<page-id>?fields=id,name,category,link,username,followers_count` —
    /// the Page identity, for health.
    ///
    /// # Errors
    ///
    /// * `FACEBOOK_NOT_CONFIGURED` — no Page id or Page token; refused before
    ///   any request, exactly as the Python `check_health` returns without
    ///   dialling when `_credentials()` raises.
    /// * [`PublishError::PageMismatch`] — the token belongs to a different Page
    ///   than the configured one.
    pub async fn identity(&self) -> Result<PageIdentity, PublishError> {
        if !self.credentials.is_complete() {
            return Err(Self::not_configured().into());
        }
        let request = HttpRequest::get(
            format!("{}/{}", self.endpoints.graph, self.credentials.page_id),
            vec![
                ("fields".to_string(), limits::PAGE_FIELDS.to_string()),
                (
                    "access_token".to_string(),
                    self.credentials.page_access_token.clone(),
                ),
            ],
        );
        let value = self.send_json(Stage::ReadPage, request).await?;
        // Python compares `str(payload.get("id", "")) != str(page_id)`, so a
        // payload with no id at all is a mismatch too, not a missing field.
        let id = string_or_empty(&value, "id");
        if id != self.credentials.page_id {
            return Err(PublishError::PageMismatch {
                expected: self.credentials.page_id.clone(),
                actual: id,
            });
        }
        Ok(PageIdentity {
            id,
            name: string_or_empty(&value, "name"),
            category: optional_string(&value, "category"),
            link: optional_string(&value, "link"),
            username: optional_string(&value, "username"),
            followers_count: value.get("followers_count").and_then(Value::as_u64),
        })
    }

    /// `POST /<page-id>/videos` (video host) — publish a video to the Page.
    async fn publish_video(
        &self,
        source: &MediaSource,
        caption: &str,
        title: Option<&str>,
    ) -> Result<PublishReceipt, PublishError> {
        let url = format!(
            "{}/{}/videos",
            self.endpoints.video, self.credentials.page_id
        );
        let mut form = vec![
            ("description".to_string(), limits::truncate_caption(caption)),
            (
                "access_token".to_string(),
                self.credentials.page_access_token.clone(),
            ),
            ("published".to_string(), "true".to_string()),
        ];
        if let Some(title) = title.filter(|title| !title.is_empty()) {
            form.push(("title".to_string(), title.to_string()));
        }

        let request = match source {
            MediaSource::LocalFile(path) => {
                let bytes = std::fs::read(path).map_err(|error| {
                    Refusal::new(
                        "FACEBOOK_MEDIA_NOT_FOUND",
                        format!(
                            "FACEBOOK_MEDIA_NOT_FOUND: no such file: {} ({error})",
                            path.display()
                        ),
                    )
                })?;
                let file_name = path.file_name().map_or_else(
                    || path.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                );
                HttpRequest::post_multipart(
                    url,
                    form,
                    MultipartFile {
                        field: "source".to_string(),
                        file_name,
                        content_type: "video/mp4".to_string(),
                        bytes,
                    },
                )
            }
            MediaSource::PublicUrl(link) => {
                form.push(("file_url".to_string(), link.clone()));
                HttpRequest::post_form(url, form)
            }
        };

        let value = self.send_publish(Stage::PublishVideo, request).await?;
        let video_id = string_or_empty(&value, "id");
        let Some(video_id) = (!video_id.is_empty()).then_some(video_id) else {
            return Err(self.unconfirmed_publish(format!(
                "POST /{}/videos answered without a video id ({}); Meta may have created the post.",
                self.credentials.page_id,
                head(&value.to_string())
            )));
        };
        Ok(PublishReceipt {
            post_url: format!(
                "https://www.facebook.com/{}/videos/{video_id}",
                self.credentials.page_id
            ),
            post_id: video_id,
            content_type: "video",
        })
    }

    /// `POST /<page-id>/photos` — publish a photo to the Page.
    async fn publish_photo(
        &self,
        source: &MediaSource,
        caption: &str,
    ) -> Result<PublishReceipt, PublishError> {
        let url = format!(
            "{}/{}/photos",
            self.endpoints.graph, self.credentials.page_id
        );
        let mut form = vec![
            ("caption".to_string(), limits::truncate_caption(caption)),
            (
                "access_token".to_string(),
                self.credentials.page_access_token.clone(),
            ),
            ("published".to_string(), "true".to_string()),
        ];

        let request = match source {
            MediaSource::LocalFile(path) => {
                let bytes = std::fs::read(path).map_err(|error| {
                    Refusal::new(
                        "FACEBOOK_MEDIA_NOT_FOUND",
                        format!(
                            "FACEBOOK_MEDIA_NOT_FOUND: no such file: {} ({error})",
                            path.display()
                        ),
                    )
                })?;
                let file_name = path.file_name().map_or_else(
                    || path.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                );
                HttpRequest::post_multipart(
                    url,
                    form,
                    MultipartFile {
                        field: "source".to_string(),
                        file_name,
                        content_type: "application/octet-stream".to_string(),
                        bytes,
                    },
                )
            }
            MediaSource::PublicUrl(link) => {
                form.push(("url".to_string(), link.clone()));
                HttpRequest::post_form(url, form)
            }
        };

        let value = self.send_publish(Stage::PublishPhoto, request).await?;
        let post_id = {
            let post_id = string_or_empty(&value, "post_id");
            if post_id.is_empty() {
                string_or_empty(&value, "id")
            } else {
                post_id
            }
        };
        let Some(post_id) = (!post_id.is_empty()).then_some(post_id) else {
            return Err(self.unconfirmed_publish(format!(
                "POST /{}/photos answered without a post id ({}); Meta may have created the post.",
                self.credentials.page_id,
                head(&value.to_string())
            )));
        };
        Ok(PublishReceipt {
            post_url: format!("https://www.facebook.com/{post_id}"),
            post_id,
            content_type: "image",
        })
    }

    /// `POST /<page-id>/feed` — publish a text post to the Page.
    async fn publish_text(
        &self,
        message: &str,
        link: Option<&str>,
    ) -> Result<PublishReceipt, PublishError> {
        let url = format!("{}/{}/feed", self.endpoints.graph, self.credentials.page_id);
        let mut form = vec![
            ("message".to_string(), limits::truncate_caption(message)),
            (
                "access_token".to_string(),
                self.credentials.page_access_token.clone(),
            ),
        ];
        if let Some(link) = link.filter(|link| !link.is_empty()) {
            form.push(("link".to_string(), link.to_string()));
        }
        let request = HttpRequest::post_form(url, form);
        let value = self.send_publish(Stage::PublishText, request).await?;
        let post_id = string_or_empty(&value, "id");
        let Some(post_id) = (!post_id.is_empty()).then_some(post_id) else {
            return Err(self.unconfirmed_publish(format!(
                "POST /{}/feed answered without a post id ({}); Meta may have created the post.",
                self.credentials.page_id,
                head(&value.to_string())
            )));
        };
        Ok(PublishReceipt {
            post_url: format!("https://www.facebook.com/{post_id}"),
            post_id,
            content_type: "text",
        })
    }

    /// `DELETE /<post-id>` — delete a Page post (hard delete; the Graph API has
    /// no soft hide here).
    ///
    /// A 2xx or a 404 is `Deleted` (404 is the same fact: the post is gone). A
    /// 401, a 429, a 5xx or a transport failure is `Pending` — the post may
    /// still be live, so the local record must not be tombstoned as gone.
    ///
    /// With no Page id or Page token the delete is refused locally as
    /// `Pending` with `FACEBOOK_NOT_CONFIGURED` and no request is sent — the
    /// Python `delete` returns `PENDING` from `_credentials()` without dialling.
    pub async fn delete(&self, post_id: &str) -> DeleteReport {
        if !self.credentials.is_complete() {
            return DeleteReport::pending(post_id, Self::not_configured().message);
        }
        let request = HttpRequest::delete(
            format!("{}/{}", self.endpoints.graph, post_id),
            vec![(
                "access_token".to_string(),
                self.credentials.page_access_token.clone(),
            )],
        );
        let response = match self.transport.send(&request).await {
            Ok(response) => response,
            Err(error) => {
                return DeleteReport::pending(
                    post_id,
                    format!("{}: {}", error.kind.as_str(), error.message),
                )
            }
        };
        let outcome = classify::classify(&response);
        if outcome.is_success()
            || matches!(outcome, classify::ResponseOutcome::ObjectNotFound { .. })
        {
            return DeleteReport::deleted(post_id);
        }
        DeleteReport::pending(
            post_id,
            format!("{}: {}", outcome.label(), outcome.user_message()),
        )
    }

    /// Settle an [`PublishError::Unconfirmed`] by reading the Page's feed back.
    ///
    /// The Graph API gives a Page post no client idempotency key and no
    /// container to poll, so the only read-back is `GET /<page-id>/feed`. The
    /// feed is eventually consistent and paginated, so a post that is not in the
    /// most recent page is **not** proof of absence: this returns
    /// [`ReconcileOutcome::Found`] when a post with the same caption is there,
    /// and [`ReconcileOutcome::Unknown`] otherwise — never `Absent`, because
    /// claiming absence would invite a retry that duplicates the post.
    ///
    /// `caption` is the caption the lost publish carried; a post with an empty
    /// caption cannot be matched by text and stays `Unknown`.
    pub async fn reconcile(
        &self,
        unconfirmed: &Unconfirmed,
        caption: &str,
    ) -> Result<ReconcileOutcome, PublishError> {
        if unconfirmed.platform != Platform::Meta {
            return Err(PublishError::CannotReconcile {
                detail: format!(
                    "the outcome belongs to {}, not Facebook",
                    unconfirmed.platform.label()
                ),
            });
        }
        if !self.credentials.is_complete() {
            return Err(Self::not_configured().into());
        }
        let page_id = unconfirmed
            .candidates
            .iter()
            .find(|candidate| candidate.kind == CandidateKind::PageId)
            .map(|candidate| candidate.id.clone())
            .unwrap_or_else(|| self.credentials.page_id.clone());
        if page_id.trim().is_empty() {
            return Err(PublishError::CannotReconcile {
                detail: "the unconfirmed outcome does not name a Page".to_string(),
            });
        }

        let request = HttpRequest::get(
            format!("{}/{page_id}/feed", self.endpoints.graph),
            vec![
                ("fields".to_string(), limits::FEED_FIELDS.to_string()),
                ("limit".to_string(), limits::FEED_LIMIT.to_string()),
                (
                    "access_token".to_string(),
                    self.credentials.page_access_token.clone(),
                ),
            ],
        );
        let value = self.send_json(Stage::ReadFeed, request).await?;

        let wanted = limits::truncate_caption(caption);
        if wanted.trim().is_empty() {
            return Ok(ReconcileOutcome::unknown(
                "the post has no caption to match against in the Page feed",
            ));
        }
        let entries = value
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in &entries {
            let message = entry
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| entry.get("description").and_then(Value::as_str));
            if message == Some(wanted.as_str()) {
                let post_id = string_or_empty(entry, "id");
                let url = entry
                    .get("permalink_url")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                return Ok(ReconcileOutcome::Found { post_id, url });
            }
        }
        Ok(ReconcileOutcome::unknown(format!(
            "the Page feed's most recent {} posts do not include a post with this caption; the \
             feed is eventually consistent, so absence is not proven — check the Page before \
             retrying",
            entries.len()
        )))
    }

    /// The `Unconfirmed` outcome for a publish POST that may have landed.
    fn unconfirmed_publish(&self, detail: String) -> PublishError {
        PublishError::Unconfirmed(Unconfirmed::new(
            Platform::Meta,
            Operation::CreatePagePost,
            vec![Candidate::page(&self.credentials.page_id)],
            Reconciliation::ReadPageFeed {
                page_id: self.credentials.page_id.clone(),
                url: self.feed_url(),
            },
            detail,
        ))
    }

    /// The read-back URL a reconciliation record names, for a human or an agent
    /// to open. Display only — never sent as-is.
    fn feed_url(&self) -> String {
        format!(
            "{}/{}/feed?fields={}&limit={}",
            self.endpoints.graph,
            self.credentials.page_id,
            limits::FEED_FIELDS,
            limits::FEED_LIMIT
        )
    }

    /// Send a publish POST and classify its answer.
    ///
    /// Every ambiguity here is [`PublishError::Unconfirmed`] naming the Page,
    /// because the Graph API has no idempotency key: a 5xx, a timeout, a
    /// truncated 2xx or a 2xx without an id may all have created the post. Only
    /// a failure that provably never left the process is a plain
    /// [`PublishError::Transport`].
    async fn send_publish(
        &self,
        stage: Stage,
        request: HttpRequest,
    ) -> Result<Value, PublishError> {
        let response = match self.transport.send(&request).await {
            Ok(response) => response,
            Err(error) if error.kind.is_pre_send() => {
                return Err(PublishError::Transport {
                    stage,
                    detail: error.message,
                })
            }
            Err(error) => {
                return Err(self.unconfirmed_publish(format!(
                    "the publish request was written and no answer came back ({}: {}). Meta may \
                     have created the post.",
                    error.kind.as_str(),
                    error.message
                )))
            }
        };

        let outcome = classify::classify(&response);
        if !outcome.is_success() {
            // A 5xx is the shape Meta answers *after* committing, so it is
            // unconfirmed rather than a clean failure. The status is the test,
            // not the classification: a 5xx carrying a JSON error envelope
            // classifies as `ApiError`, and one without classifies as
            // `UnexpectedStatus`, but both may have committed.
            if (500..600).contains(&response.status) {
                return Err(self.unconfirmed_publish(format!(
                    "the publish request answered HTTP {} ({}); Meta may have created the post \
                     before failing.",
                    response.status,
                    outcome.label()
                )));
            }
            // A 2xx whose body is not JSON is a truncated answer: the post may
            // exist and the id was lost with the body.
            if response.is_success() {
                return Err(self.unconfirmed_publish(format!(
                    "the publish request answered {} with a body that is not JSON ({}); Meta may \
                     have created the post.",
                    response.status,
                    head(&response.body)
                )));
            }
            return Err(PublishError::Response { stage, outcome });
        }

        match serde_json::from_str::<Value>(&response.body) {
            Ok(value) => Ok(value),
            Err(_) => Err(self.unconfirmed_publish(format!(
                "the publish request answered {} with a body that is not JSON ({}); Meta may \
                 have created the post.",
                response.status,
                head(&response.body)
            ))),
        }
    }

    async fn send_json(&self, stage: Stage, request: HttpRequest) -> Result<Value, PublishError> {
        let response =
            self.transport
                .send(&request)
                .await
                .map_err(|error| PublishError::Transport {
                    stage,
                    detail: error.message,
                })?;
        let outcome = classify::classify(&response);
        if !outcome.is_success() {
            return Err(PublishError::Response { stage, outcome });
        }
        let value: Value =
            serde_json::from_str(&response.body).map_err(|_| PublishError::MalformedBody {
                stage,
                detail: head(&response.body),
            })?;
        // Python's `check()` refuses a payload that is not a JSON object
        // ("unexpected payload"); a list or scalar is not a Graph answer.
        if !value.is_object() {
            return Err(PublishError::MalformedBody {
                stage,
                detail: head(&response.body),
            });
        }
        Ok(value)
    }
}

fn optional_string(value: &Value, field: &str) -> Option<String> {
    let text = string_or_empty(value, field);
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// A Graph field as a string: a JSON string as-is, a number by its decimal form,
/// anything else empty. Mirrors Python's `str(payload.get(field, ""))` for the
/// scalar shapes the Graph API actually returns.
fn string_or_empty(value: &Value, field: &str) -> String {
    match value.get(field) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_never_render_their_token() {
        let credentials = Credentials::new("111111111111111", "SECRET-TOKEN");
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("SECRET-TOKEN"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(rendered.contains("111111111111111"), "{rendered}");
    }

    #[test]
    fn a_page_never_renders_its_token() {
        let page = Page {
            id: "111111111111111".to_string(),
            name: "Page A".to_string(),
            access_token: "SECRET-PAGE-TOKEN".to_string(),
            category: "Software".to_string(),
            link: "https://www.facebook.com/111111111111111".to_string(),
            tasks: vec!["MANAGE".to_string()],
        };
        let rendered = format!("{page:?}");
        assert!(!rendered.contains("SECRET-PAGE-TOKEN"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
    }

    #[test]
    fn a_page_with_no_tasks_is_assumed_publishable_and_one_without_manage_is_not() {
        let mut page = Page {
            id: "1".to_string(),
            name: "P".to_string(),
            access_token: String::new(),
            category: String::new(),
            link: String::new(),
            tasks: Vec::new(),
        };
        assert!(page.can_publish(), "no tasks reported means not reported");
        page.tasks = vec!["ANALYZE".to_string()];
        assert!(!page.can_publish());
        page.tasks = vec!["CREATE_CONTENT".to_string()];
        assert!(page.can_publish());
        page.tasks = vec!["manage".to_string()];
        assert!(page.can_publish(), "task matching is case-insensitive");
    }

    #[test]
    fn a_public_listing_never_carries_the_page_token() {
        let page = Page {
            id: "111111111111111".to_string(),
            name: "Page A".to_string(),
            access_token: "SECRET-PAGE-TOKEN".to_string(),
            category: "Software".to_string(),
            link: "https://www.facebook.com/111111111111111".to_string(),
            tasks: vec!["MANAGE".to_string()],
        };
        let listing = public_page_listing(&[page]);
        assert!(listing[0].has_page_token);
        let rendered = format!("{listing:?}");
        assert!(!rendered.contains("SECRET-PAGE-TOKEN"), "{rendered}");
    }

    #[test]
    fn select_page_uses_the_only_page() {
        let only = Page {
            id: "111111111111111".to_string(),
            name: "Only Page".to_string(),
            access_token: "t".to_string(),
            category: String::new(),
            link: String::new(),
            tasks: Vec::new(),
        };
        let pages = [only];
        assert_eq!(
            select_page(&pages, None).expect("one page").id,
            "111111111111111"
        );
    }

    #[test]
    fn select_page_honours_an_explicit_id() {
        let pages = [
            Page {
                id: "111111111111111".to_string(),
                name: "A".to_string(),
                access_token: "t".to_string(),
                category: String::new(),
                link: String::new(),
                tasks: Vec::new(),
            },
            Page {
                id: "222222222222222".to_string(),
                name: "B".to_string(),
                access_token: "t".to_string(),
                category: String::new(),
                link: String::new(),
                tasks: Vec::new(),
            },
        ];
        assert_eq!(
            select_page(&pages, Some("222222222222222"))
                .expect("explicit id")
                .id,
            "222222222222222"
        );
    }

    #[test]
    fn select_page_rejects_an_unknown_id_and_lists_the_available_pages() {
        let pages = [Page {
            id: "111111111111111".to_string(),
            name: "A".to_string(),
            access_token: "t".to_string(),
            category: String::new(),
            link: String::new(),
            tasks: Vec::new(),
        }];
        let refusal = select_page(&pages, Some("555")).expect_err("unknown id");
        assert_eq!(refusal.code, "FACEBOOK_PAGE_NOT_FOUND");
        assert!(refusal.message.starts_with("FACEBOOK_PAGE_NOT_FOUND"));
        assert!(refusal.message.contains("111111111111111"));
        assert!(refusal
            .message
            .contains("never publishes as a personal profile"));
    }

    #[test]
    fn select_page_refuses_to_guess_between_several_pages() {
        let pages = [
            Page {
                id: "111111111111111".to_string(),
                name: "A".to_string(),
                access_token: "t".to_string(),
                category: String::new(),
                link: String::new(),
                tasks: Vec::new(),
            },
            Page {
                id: "222222222222222".to_string(),
                name: "B".to_string(),
                access_token: "t".to_string(),
                category: String::new(),
                link: String::new(),
                tasks: Vec::new(),
            },
        ];
        let refusal = select_page(&pages, None).expect_err("ambiguous");
        assert_eq!(refusal.code, "FACEBOOK_PAGE_REQUIRED");
        assert!(refusal.message.contains("administers 2 Pages"));
        assert!(refusal.message.contains("never guesses"));
    }

    #[test]
    fn select_page_with_no_pages_is_an_explicit_requirement() {
        let refusal = select_page(&[], None).expect_err("no pages");
        assert_eq!(refusal.code, "FACEBOOK_PAGE_REQUIRED");
        assert!(refusal
            .message
            .contains("Personal profiles have no publishing API"));
    }

    #[test]
    fn the_endpoints_default_to_the_pinned_version_and_both_hosts() {
        let endpoints = Endpoints::default();
        assert_eq!(endpoints.graph, "https://graph.facebook.com/v26.0");
        assert_eq!(endpoints.video, "https://graph-video.facebook.com/v26.0");
        assert_eq!(GRAPH_API_VERSION, "v26.0");
    }
}
