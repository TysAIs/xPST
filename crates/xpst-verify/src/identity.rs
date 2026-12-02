//! The identity requests `auth status` sends, and how their answers classify.
//!
//! This is the read-only half of the shipped `collect_live_auth_status_async`:
//! one request per platform, to the endpoint that answers *who is this
//! credential*, and a verdict derived from the answer. It publishes nothing,
//! changes nothing on the account, and never refreshes a token.
//!
//! **Why the endpoints are these five.** They are the ones the shipped
//! uploaders' `check_health()` already call, so a verdict here means the same
//! thing a verdict there does:
//!
//! | platform | request | cost |
//! |---|---|---|
//! | YouTube | `GET /youtube/v3/channels?part=snippet&mine=true` | 1 quota unit |
//! | X | `GET /2/users/me` (bearer) | free |
//! | Instagram | `GET /{ig-id}?fields=id,username` (Graph) | free |
//! | Bluesky | `POST /xrpc/com.atlas.server.createSession` | free |
//! | Mastodon | `GET /api/v1/accounts/verify_credentials` | free |
//!
//! **What is deliberately absent.** X's cookie session and Instagram's
//! instagrapi session are browser sessions, not bearer tokens: the identity
//! endpoints above cannot use them, so they classify as
//! [`Verdict::Unsupported`] rather than as a failed call. TikTok has no
//! identity endpoint at all (its source check is local: yt-dlp plus a cookie
//! jar), so it is decided offline. Threads, Facebook and Messenger are
//! Graph-token destinations whose identity call is a different endpoint per
//! account type; they stay offline too.
//!
//! **Never refresh.** An expired access token is [`Verdict::Expired`] — it
//! carries the stored expiry and the fact that a refresh token exists — and the
//! caller decides. Refreshing here would rewrite a credential file the operator
//! shares with other lanes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value as Json;
use xpst_auth::credentials::CredentialStore;
use xpst_auth::Platform;

use crate::classify::{classify, Attempt, Context, Verdict};
use crate::platform::{Method, Request};
use crate::secret::Secret;
use crate::transport::Transport;

/// The per-platform live-check ceiling (`LIVE_CHECK_TIMEOUT_SECONDS`).
pub const LIVE_CHECK_TIMEOUT_SECONDS: u64 = 90;

/// The Graph API version the shipped engine pins (`graph_api_url`).
pub const GRAPH_API_VERSION: &str = "v21.0";

/// What one platform's identity probe produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityProbe {
    /// The verdict, in the shipped classifier's vocabulary.
    pub verdict: Verdict,
    /// The auth mode the probe actually used, when it differs from the
    /// configured one (Instagram's `graph_api` next to a `session` entry).
    pub auth_mode: Option<String>,
    /// Non-secret facts the payload carries (`channel_name`, `username`, …).
    pub details: Vec<(String, String)>,
    /// The probe classification, set ONLY when a request was actually sent.
    ///
    /// A decided plan (no credential, disabled, a credential shape the endpoint
    /// cannot use) is not a probe result, so it carries no classification —
    /// which is what the shipped `PlatformHealth.details` says too: `{}` for
    /// every local short-circuit, and `probe_class` only from
    /// `classify_probe_failure`.
    pub probe_class: Option<&'static str>,
}

impl IdentityProbe {
    fn new(verdict: Verdict) -> Self {
        Self {
            verdict,
            auth_mode: None,
            details: Vec::new(),
            probe_class: None,
        }
    }

    fn with_detail(mut self, key: &str, value: impl Into<String>) -> Self {
        self.details.push((key.to_string(), value.into()));
        self
    }

    fn with_auth_mode(mut self, mode: &str) -> Self {
        self.auth_mode = Some(mode.to_string());
        self
    }

    fn with_probe_class(mut self, class: &'static str) -> Self {
        self.probe_class = Some(class);
        self
    }

    /// The verdict's own sentence, which is what the payload's `error` carries.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        match &self.verdict {
            Verdict::Authenticated { .. } => None,
            other => Some(other.detail().to_string()),
        }
    }

    /// Whether the credential was proven usable.
    #[must_use]
    pub fn authenticated(&self) -> bool {
        self.verdict.proven_live()
    }
}

/// The credential facts one platform's plan needs, read from the config view.
///
/// A plain struct rather than the config type so the planner can be driven from
/// a test without a profile on disk.
#[derive(Debug, Clone, Default)]
pub struct CredentialInput {
    /// `accounts.<platform>.enabled`.
    pub enabled: bool,
    /// `accounts.<platform>.auth_mode`, verbatim.
    pub auth_mode: String,
    /// The resolved token file (YouTube).
    pub token_file: Option<PathBuf>,
    /// The resolved cookie jar (X).
    pub cookies_file: Option<PathBuf>,
    /// The resolved session file (Instagram).
    pub session_file: Option<PathBuf>,
    /// `accounts.x.bearer_token`.
    pub bearer_token: Option<String>,
    /// `accounts.instagram.graph_access_token`.
    pub graph_access_token: Option<String>,
    /// `accounts.instagram.graph_ig_user_id`.
    pub graph_ig_user_id: Option<String>,
    /// `accounts.bluesky.identifier`.
    pub bluesky_identifier: Option<String>,
    /// `accounts.bluesky.service`.
    pub bluesky_service: Option<String>,
}

/// One platform's plan: either already decided, or one request to send.
#[derive(Debug)]
pub enum IdentityPlan {
    /// Nothing to send; the verdict is known locally.
    Decided(IdentityProbe),
    /// Send this request once.
    Call {
        /// The request.
        request: Request,
        /// A refresh path exists, so a 401 is `expired` rather than `rejected`.
        refreshable: bool,
        /// The auth mode the call uses.
        auth_mode: String,
    },
}

/// Build the plan for one platform.
///
/// `config_dir` is the profile root; the credential store is read through
/// `xpst-auth` (the profile-path store the shipped engine writes) and only when
/// its key material already exists, so a status read never creates one.
#[must_use]
pub fn plan(platform: Platform, input: &CredentialInput, config_dir: &Path) -> IdentityPlan {
    match platform {
        Platform::YouTube => youtube(input),
        Platform::X => x(input),
        Platform::Instagram => instagram(input),
        Platform::Bluesky => bluesky(input, config_dir),
        // No identity endpoint in this slice: decided offline by the caller.
        Platform::TikTok
        | Platform::Threads
        | Platform::Facebook
        | Platform::Messenger
        | Platform::Rumble
        | Platform::Local => IdentityPlan::Decided(IdentityProbe::new(Verdict::Unsupported {
            detail: format!(
                "{} has no read-only identity endpoint in the Rust engine yet",
                platform.as_str()
            ),
        })),
    }
}

/// Execute a plan, at most one request.
#[must_use]
pub fn execute(plan: IdentityPlan, transport: &dyn Transport, timeout: Duration) -> IdentityProbe {
    match plan {
        IdentityPlan::Decided(probe) => probe,
        IdentityPlan::Call {
            request,
            refreshable,
            auth_mode,
        } => {
            let attempt = transport.send(&request, timeout);
            let verdict = classify(&attempt, Context::new(request.platform, refreshable));
            let class = match &verdict {
                Verdict::Authenticated { .. } => "ok",
                Verdict::Expired { .. } | Verdict::Rejected { .. } => "invalid_credentials",
                // A rate limit, a 5xx, a timeout or a lost connection proves
                // nothing about the credential: the probe is unverified.
                Verdict::Network { .. } => "unverified",
                Verdict::NoCredential { .. } | Verdict::Unsupported { .. } => "unverified",
            };
            let mut probe = IdentityProbe::new(verdict)
                .with_auth_mode(&auth_mode)
                .with_probe_class(class);
            if let Attempt::Status { body, .. } = &attempt {
                if let Some(label) = request.platform.label_from_body(body) {
                    probe = probe.with_detail(label_key(request.platform), label);
                }
            }
            probe
        }
    }
}

/// The detail key the shipped uploader uses for the account label.
fn label_key(platform: crate::platform::Platform) -> &'static str {
    match platform {
        crate::platform::Platform::YouTube => "channel_name",
        crate::platform::Platform::X => "username",
        crate::platform::Platform::Instagram => "username",
        crate::platform::Platform::Bluesky => "handle",
        // Mastodon never reaches here: it is decided offline in this slice.
        crate::platform::Platform::Mastodon => "username",
    }
}

// ---------------------------------------------------------------------------
// YouTube
// ---------------------------------------------------------------------------

/// `YouTubeUploader.check_health()`: `channels.list(part=snippet, mine=true)`.
///
/// The token document is the credential. A missing or unusable one is decided
/// locally with the shipped sentence, so an unconfigured profile makes no call.
fn youtube(input: &CredentialInput) -> IdentityPlan {
    if !input.enabled {
        return IdentityPlan::Decided(disabled("oauth"));
    }
    let Some(path) = input.token_file.as_deref() else {
        return IdentityPlan::Decided(no_credential(
            "oauth",
            "YouTube is not configured yet (no stored OAuth token). Run: xpst auth youtube",
        ));
    };
    let Ok(body) = std::fs::read_to_string(path) else {
        return IdentityPlan::Decided(no_credential(
            "oauth",
            "YouTube is not configured yet (no stored OAuth token). Run: xpst auth youtube",
        ));
    };
    let Ok(document) = serde_json::from_str::<Json>(&body) else {
        return IdentityPlan::Decided(no_credential(
            "oauth",
            "YouTube is not configured yet (no stored OAuth token). Run: xpst auth youtube",
        ));
    };
    let access = document
        .get("token")
        .and_then(Json::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if access.is_empty() {
        // The token FILE exists but carries no access token: `_get_service_direct`
        // loads it, finds it unusable and raises this sentence. A missing file is
        // the different, earlier verdict above.
        return IdentityPlan::Decided(no_credential(
            "oauth",
            "YouTube credentials expired or invalid. Run: xpst auth youtube",
        ));
    }
    // A refresh token means a refusal is recoverable, which is what separates
    // `expired` from `rejected`.
    let refreshable = document
        .get("refresh_token")
        .and_then(Json::as_str)
        .is_some_and(|token| !token.trim().is_empty());
    IdentityPlan::Call {
        request: Request::bearer(
            crate::platform::Platform::YouTube,
            "https://www.googleapis.com/youtube/v3/channels?part=snippet&mine=true",
            Secret::new(access),
        ),
        refreshable,
        auth_mode: "oauth".to_string(),
    }
}

// ---------------------------------------------------------------------------
// X
// ---------------------------------------------------------------------------

/// `XUploader.check_health()`: a bearer token answers `GET /2/users/me`; a
/// cookie session cannot, so it is `unsupported` rather than a failed call.
fn x(input: &CredentialInput) -> IdentityPlan {
    let mode = if input.auth_mode == "api_v2" {
        "api_v2"
    } else {
        "cookies"
    };
    if !input.enabled {
        return IdentityPlan::Decided(disabled(mode));
    }
    if let Some(token) = input
        .bearer_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        return IdentityPlan::Call {
            request: Request::bearer(
                crate::platform::Platform::X,
                "https://api.x.com/2/users/me",
                Secret::new(token),
            ),
            refreshable: false,
            auth_mode: "api_v2".to_string(),
        };
    }
    if input.auth_mode == "api_v2" {
        // `XUploader._check_health_api_v2`: no bearer AND no OAuth1 quartet.
        return IdentityPlan::Decided(
            no_credential(
                "api_v2",
                "X_API_V2_NOT_CONFIGURED: API credentials are missing",
            )
            .with_detail("auth_mode", "api_v2")
            .with_detail("probe", "api_v2"),
        );
    }
    if input.cookies_file.as_deref().is_some_and(Path::exists) {
        return IdentityPlan::Decided(
            IdentityProbe::new(Verdict::Unsupported {
                detail: "stored auth is a browser cookie session (auth_mode=cookies); \
                         GET /2/users/me needs a bearer token, so no request was sent"
                    .to_string(),
            })
            .with_auth_mode("cookies"),
        );
    }
    IdentityPlan::Decided(no_credential(
        "cookies",
        "X cookies not found. Run: xpst auth x",
    ))
}

// ---------------------------------------------------------------------------
// Instagram
// ---------------------------------------------------------------------------

/// `InstagramUploader.check_health()`: a Graph token answers
/// `GET /{ig-id}?fields=id,username`; an instagrapi session cannot.
fn instagram(input: &CredentialInput) -> IdentityPlan {
    let graph_token = input
        .graph_access_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty());
    let ig_id = input
        .graph_ig_user_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    // `_auth_mode_for`: graph_api only when the mode is selected AND a token is
    // actually present; otherwise the session path is what would really be used.
    let effective = if input.auth_mode == "graph_api" && graph_token.is_some() {
        "graph_api"
    } else {
        "session"
    };
    if !input.enabled {
        return IdentityPlan::Decided(disabled(effective));
    }
    if input.auth_mode == "graph_api" {
        return match (graph_token, ig_id) {
            (Some(token), Some(id)) => IdentityPlan::Call {
                request: Request::bearer(
                    crate::platform::Platform::Instagram,
                    format!(
                        "https://graph.facebook.com/{GRAPH_API_VERSION}/{id}?fields=id,username"
                    ),
                    Secret::new(token),
                ),
                refreshable: false,
                auth_mode: "graph_api".to_string(),
            },
            _ => IdentityPlan::Decided(
                no_credential(
                    effective,
                    "IG_GRAPH_API_NOT_CONFIGURED: graph_access_token and graph_ig_user_id are \
                     required",
                )
                .with_detail("auth_mode", "graph_api")
                .with_detail("probe", "graph_api"),
            ),
        };
    }
    if input.session_file.as_deref().is_some_and(Path::exists) {
        return IdentityPlan::Decided(
            IdentityProbe::new(Verdict::Unsupported {
                detail: "stored auth is an instagrapi session file, not a Graph access token; \
                         the read-only Graph identity call cannot use it"
                    .to_string(),
            })
            .with_auth_mode(effective),
        );
    }
    IdentityPlan::Decided(no_credential(
        effective,
        "Instagram session file not found. Run: xpst auth instagram",
    ))
}

// ---------------------------------------------------------------------------
// Bluesky
// ---------------------------------------------------------------------------

/// `BlueskyUploader.check_health()`: a cached session JWT is a bearer token; an
/// app password is not, so the identity call is `createSession`.
fn bluesky(input: &CredentialInput, config_dir: &Path) -> IdentityPlan {
    if !input.enabled {
        return IdentityPlan::Decided(disabled("app_password"));
    }
    let Some(identifier) = input
        .bluesky_identifier
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return IdentityPlan::Decided(
            no_credential("app_password", "Bluesky handle is not configured.")
                .with_detail("auth_mode", "app_password"),
        );
    };
    let service = input
        .bluesky_service
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("https://bsky.social")
        .trim_end_matches('/')
        .to_string();

    let store = CredentialStore::new(config_dir);
    if let Some(session) = store.retrieve_json("bluesky_session") {
        if let Some(access) = session
            .get("accessJwt")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            return IdentityPlan::Call {
                request: Request::bearer(
                    crate::platform::Platform::Bluesky,
                    format!("{service}/xrpc/com.atproto.server.getSession"),
                    Secret::new(access),
                ),
                refreshable: false,
                auth_mode: "app_password".to_string(),
            };
        }
    }
    let Some(app_password) = store
        .retrieve("bluesky_app_password")
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
    else {
        // `BlueskyUploader.check_health()`: the sentence carries no next step,
        // and `details` names the mode.
        return IdentityPlan::Decided(
            no_credential("app_password", "Bluesky app password is not stored.")
                .with_detail("auth_mode", "app_password"),
        );
    };
    let body = serde_json::json!({
        "identifier": identifier,
        "password": app_password,
    })
    .to_string();
    IdentityPlan::Call {
        request: Request::json_post(
            crate::platform::Platform::Bluesky,
            format!("{service}/xrpc/com.atproto.server.createSession"),
            Secret::new(body),
        ),
        refreshable: false,
        auth_mode: "app_password".to_string(),
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn disabled(auth_mode: &str) -> IdentityProbe {
    IdentityProbe::new(Verdict::Rejected {
        detail: "disabled".to_string(),
    })
    .with_auth_mode(auth_mode)
}

fn no_credential(auth_mode: &str, detail: &str) -> IdentityProbe {
    IdentityProbe::new(Verdict::NoCredential {
        detail: detail.to_string(),
    })
    .with_auth_mode(auth_mode)
}

/// The method a plan's request uses, for a test that asserts "one GET".
#[must_use]
pub fn method_of(plan: &IdentityPlan) -> Option<Method> {
    match plan {
        IdentityPlan::Call { request, .. } => Some(request.method),
        IdentityPlan::Decided(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> CredentialInput {
        CredentialInput {
            enabled: true,
            ..CredentialInput::default()
        }
    }

    #[test]
    fn a_fresh_profile_makes_no_call() {
        let fresh = input();
        for platform in [
            Platform::YouTube,
            Platform::X,
            Platform::Instagram,
            Platform::Bluesky,
        ] {
            let plan = plan(platform, &fresh, Path::new("/nonexistent"));
            assert!(
                matches!(plan, IdentityPlan::Decided(_)),
                "{platform:?} must not plan a call on a fresh profile"
            );
        }
    }

    #[test]
    fn a_cookie_session_is_unsupported_not_a_failed_call() {
        let mut facts = input();
        facts.cookies_file = Some(PathBuf::from("/etc/hostname"));
        match plan(Platform::X, &facts, Path::new("/nonexistent")) {
            IdentityPlan::Decided(probe) => {
                assert!(matches!(probe.verdict, Verdict::Unsupported { .. }));
                assert_eq!(probe.auth_mode.as_deref(), Some("cookies"));
            }
            other => panic!("expected a decided plan, got {other:?}"),
        }
    }

    #[test]
    fn a_bearer_token_becomes_exactly_one_get() {
        let mut facts = input();
        facts.bearer_token = Some("token-value".to_string());
        let plan = plan(Platform::X, &facts, Path::new("/nonexistent"));
        assert_eq!(method_of(&plan), Some(Method::Get));
    }

    #[test]
    fn a_disabled_platform_never_plans_a_call() {
        let mut facts = input();
        facts.enabled = false;
        facts.bearer_token = Some("token-value".to_string());
        assert!(matches!(
            plan(Platform::X, &facts, Path::new("/nonexistent")),
            IdentityPlan::Decided(_)
        ));
    }

    #[test]
    fn graph_instagram_needs_both_the_token_and_the_id() {
        let mut facts = input();
        facts.auth_mode = "graph_api".to_string();
        facts.graph_access_token = Some("token".to_string());
        assert!(matches!(
            plan(Platform::Instagram, &facts, Path::new("/nonexistent")),
            IdentityPlan::Decided(_)
        ));
        facts.graph_ig_user_id = Some("17841400000000000".to_string());
        assert_eq!(
            method_of(&plan(
                Platform::Instagram,
                &facts,
                Path::new("/nonexistent")
            )),
            Some(Method::Get)
        );
    }

    #[test]
    fn tiktok_has_no_identity_endpoint() {
        assert!(matches!(
            plan(Platform::TikTok, &input(), Path::new("/nonexistent")),
            IdentityPlan::Decided(_)
        ));
    }
}
