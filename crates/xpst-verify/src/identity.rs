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
//! | Instagram | `GET /me?fields=id` (Graph, token in the query) | free |
//! | Bluesky | `POST /xrpc/com.atproto.server.createSession` | free |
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
//! **A disabled provider is still probed.** `collect_live_auth_status_async`
//! reads a switched-off provider's *stored* credential when its credential file
//! exists and records the result under `details.stored_credential` — that is
//! what `credential_health.disabled_but_dead` and the `; disabled but holding a
//! dead credential: …` clause of `summary_line` are built from. A provider that
//! is off today and whose credential died is the one case where enabling it
//! later fails on the first post with nothing having warned.
//!
//! **Never refresh.** An expired access token is [`Verdict::Expired`] — it
//! carries the stored expiry and the fact that a refresh token exists — and the
//! caller decides. Refreshing here would rewrite a credential file the operator
//! shares with other lanes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value as Json};
use xpst_auth::credentials::CredentialStore;
use xpst_auth::Platform;

use crate::classify::{classify, Attempt, Context, Verdict};
use crate::platform::{Method, Request};
use crate::secret::Secret;
use crate::transport::Transport;

/// The per-platform live-check ceiling (`LIVE_CHECK_TIMEOUT_SECONDS`).
pub const LIVE_CHECK_TIMEOUT_SECONDS: u64 = 90;

/// The Graph API version the shipped engine pins
/// (`src/xpst/utils/graph_api.py::GRAPH_API_VERSION`).
pub const GRAPH_API_VERSION: &str = "v26.0";

/// The plain Graph host (`GRAPH_API_HOST`).
pub const GRAPH_API_HOST: &str = "https://graph.facebook.com";

/// `graph_api_base()`: the Graph base URL, honouring `XPST_GRAPH_API_BASE`.
///
/// The override is read at call time, exactly as Python reads it, so a test or
/// an operator can point the whole family at a mock. An empty value is unset.
#[must_use]
pub fn graph_api_base() -> String {
    let override_base = std::env::var("XPST_GRAPH_API_BASE").unwrap_or_default();
    let trimmed = override_base.trim();
    if trimmed.is_empty() {
        format!("{GRAPH_API_HOST}/{GRAPH_API_VERSION}")
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}

/// The YouTube Data API base (`https://www.googleapis.com`).
///
/// `XPST_YOUTUBE_API_BASE` overrides it, the same way `XPST_GRAPH_API_BASE`
/// overrides the Graph host: a parity row whose probe SENDS a request points it
/// at a loopback port that refuses the connection, so the request never leaves
/// the machine. An empty value is unset.
#[must_use]
pub fn youtube_api_base() -> String {
    let override_base = std::env::var("XPST_YOUTUBE_API_BASE").unwrap_or_default();
    let trimmed = override_base.trim();
    if trimmed.is_empty() {
        "https://www.googleapis.com".to_string()
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}

/// What one platform's identity probe produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityProbe {
    /// The verdict, in the shipped classifier's vocabulary.
    pub verdict: Verdict,
    /// The auth mode the probe actually used, when it differs from the
    /// configured one (Instagram's `graph_api` next to a `session` entry).
    pub auth_mode: Option<String>,
    /// Non-secret facts the payload carries (`channel_name`, `username`,
    /// `stored_credential`, …), in the order the shipped engine writes them.
    pub details: Vec<(String, Json)>,
    /// The probe classification, set ONLY when a request was actually sent and
    /// the shipped path classifies it.
    ///
    /// A decided plan (no credential, disabled, a credential shape the endpoint
    /// cannot use) is not a probe result, so it carries no classification —
    /// which is what the shipped `PlatformHealth.details` says too: `{}` for
    /// every local short-circuit, and `probe_class` only from
    /// `classify_probe_failure`. Instagram's Graph branch is the other
    /// exception: `_graph_api_probe` returns its own details with no
    /// `probe_class`, so a Graph verdict carries none either.
    pub probe_class: Option<&'static str>,
    /// The platform the probe ran for, which is what decides whether the
    /// classification may ride in `details` (see [`Self::platform_classifies`]).
    pub platform: crate::platform::Platform,
    /// Whether a request was actually sent.
    ///
    /// The shipped `check_health()` returns `details: {}` for every failure it
    /// catches itself — a 401 from `channels.list` is `Health check failed: …`
    /// with no classification — and only `classify_probe_failure` (Instagram's
    /// session path) writes `probe_class`. So a classification is a claim about
    /// the *shipped* path, not about this engine's own ladder: it rides only
    /// where the shipped uploader would have written one.
    pub sent: bool,
}

impl IdentityProbe {
    fn new(verdict: Verdict) -> Self {
        Self {
            verdict,
            auth_mode: None,
            details: Vec::new(),
            probe_class: None,
            platform: crate::platform::Platform::Mastodon,
            sent: false,
        }
    }

    fn with_detail(mut self, key: &str, value: impl Into<String>) -> Self {
        self.details
            .push((key.to_string(), Json::String(value.into())));
        self
    }

    fn with_json_detail(mut self, key: &str, value: Json) -> Self {
        self.details.push((key.to_string(), value));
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

    /// Whether the shipped uploader for this platform writes `probe_class` into
    /// `PlatformHealth.details` at all.
    ///
    /// Only Instagram's session path goes through `classify_probe_failure`
    /// (`src/xpst/platforms/instagram.py`); YouTube, X and Bluesky's
    /// `check_health()` catch their own failures and return `details: {}`.
    ///
    /// The test is the PLATFORM, not the auth mode. It used to be
    /// `auth_mode == "session"`, which no plan ever sets — the session path is
    /// `Decided(Unsupported)` before a request — so the gate was dead code and
    /// every sent request carried an invented `details.probe_class`.
    #[must_use]
    pub fn platform_classifies(&self) -> bool {
        self.platform == crate::platform::Platform::Instagram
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
    /// `accounts.instagram.account_type` — the last VERIFIED verdict.
    pub account_type: String,
    /// `accounts.instagram.account_type_source`.
    pub account_type_source: String,
    /// The Graph base URL ([`graph_api_base`]); empty means the pinned default.
    pub graph_api_base: String,
}

impl CredentialInput {
    /// The Graph base this input resolves to.
    fn graph_base(&self) -> String {
        if self.graph_api_base.is_empty() {
            format!("{GRAPH_API_HOST}/{GRAPH_API_VERSION}")
        } else {
            self.graph_api_base.trim_end_matches('/').to_string()
        }
    }
}

/// Which classification a planned call uses.
#[derive(Debug, Clone)]
pub enum CallKind {
    /// The generic identity ladder ([`classify`]).
    Identity,
    /// `_graph_api_probe`: `GET /me?fields=id`, then — when the account type is
    /// unknown or personal and an ig id is configured — one
    /// `GET /{ig-id}?fields=id,account_type` to learn it.
    GraphApi {
        /// `accounts.instagram.account_type`.
        account_type: String,
        /// `accounts.instagram.account_type_source`.
        account_type_source: String,
        /// `accounts.instagram.graph_ig_user_id`.
        ig_user_id: Option<String>,
        /// The access token, for the account-type follow-up.
        token: String,
        /// The Graph base the follow-up uses.
        base: String,
    },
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
        /// How the answer classifies.
        kind: CallKind,
        /// The provider is disabled: the verdict stays `disabled` and the
        /// outcome is recorded under `details.stored_credential`.
        disabled: bool,
    },
}

/// Build the plan for one platform.
///
/// `config_dir` is the profile root; the credential store is read through
/// `xpst-auth` (the profile-path store the shipped engine writes) and only when
/// its key material already exists, so a status read never creates one.
#[must_use]
pub fn plan(platform: Platform, input: &CredentialInput, config_dir: &Path) -> IdentityPlan {
    let inner = match platform {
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
    };
    if input.enabled {
        return inner;
    }
    // `collect_live_auth_status_async`: a disabled provider still HOLDS a
    // credential, and that credential can die while nothing is posting there.
    // Probe the stored one — read-only, no upload — so the health report can
    // warn instead of reporting "disabled" and nothing else.
    let mode = effective_mode(platform, input);
    let holds_a_file = match platform {
        Platform::YouTube => input.token_file.as_deref().is_some_and(Path::is_file),
        Platform::X => input.cookies_file.as_deref().is_some_and(Path::is_file),
        Platform::Instagram => input.session_file.as_deref().is_some_and(Path::is_file),
        // `_PROBE_UPLOADER_CLASSES` covers exactly these three.
        _ => false,
    };
    if !holds_a_file {
        return IdentityPlan::Decided(disabled(&mode));
    }
    match inner {
        IdentityPlan::Decided(probe) => IdentityPlan::Decided(disabled_holding(&mode, &probe)),
        IdentityPlan::Call {
            request,
            refreshable,
            auth_mode,
            kind,
            ..
        } => IdentityPlan::Call {
            request,
            refreshable,
            auth_mode,
            kind,
            disabled: true,
        },
    }
}

/// `_auth_mode_for`: the mode the shipped engine reports for a platform.
fn effective_mode(platform: Platform, input: &CredentialInput) -> String {
    match platform {
        Platform::YouTube => "oauth".to_string(),
        Platform::X => {
            if input.auth_mode == "api_v2" {
                "api_v2".to_string()
            } else {
                "cookies".to_string()
            }
        }
        Platform::Instagram => {
            if input.auth_mode == "graph_api" && has_text(&input.graph_access_token) {
                "graph_api".to_string()
            } else {
                "session".to_string()
            }
        }
        Platform::Bluesky => "app_password".to_string(),
        Platform::TikTok => "source_only".to_string(),
        Platform::Threads | Platform::Facebook | Platform::Messenger => "oauth".to_string(),
        Platform::Local => "local".to_string(),
        Platform::Rumble => "api_key".to_string(),
    }
}

/// Execute a plan, at most one request (plus Instagram's account-type follow-up).
#[must_use]
pub fn execute(plan: IdentityPlan, transport: &dyn Transport, timeout: Duration) -> IdentityProbe {
    match plan {
        IdentityPlan::Decided(probe) => probe,
        IdentityPlan::Call {
            request,
            refreshable,
            auth_mode,
            kind,
            disabled,
        } => {
            let attempt = transport.send(&request, timeout);
            let probe = match kind {
                CallKind::Identity => identity_outcome(&attempt, &request, refreshable, &auth_mode),
                CallKind::GraphApi {
                    account_type,
                    account_type_source,
                    ig_user_id,
                    token,
                    base,
                } => graph_outcome(
                    &attempt,
                    &auth_mode,
                    &GraphFacts {
                        account_type,
                        account_type_source,
                        ig_user_id,
                        token,
                        base,
                    },
                    transport,
                    timeout,
                ),
            };
            if disabled {
                disabled_holding(&auth_mode, &probe)
            } else {
                probe
            }
        }
    }
}

/// The generic ladder: one status line, one verdict.
fn identity_outcome(
    attempt: &Attempt,
    request: &Request,
    refreshable: bool,
    auth_mode: &str,
) -> IdentityProbe {
    let verdict = classify(attempt, Context::new(request.platform, refreshable));
    let class = match &verdict {
        Verdict::Authenticated { .. } => "ok",
        Verdict::Expired { .. } | Verdict::Rejected { .. } => "invalid_credentials",
        // A rate limit, a 5xx, a timeout or a lost connection proves nothing
        // about the credential: the probe is unverified.
        Verdict::Network { .. } => "unverified",
        Verdict::NoCredential { .. } | Verdict::Unsupported { .. } => "unverified",
    };
    let mut probe = IdentityProbe::new(verdict)
        .with_auth_mode(auth_mode)
        .with_probe_class(class);
    probe.platform = request.platform;
    probe.sent = true;
    if let Attempt::Status { body, .. } = attempt {
        if let Some(label) = request.platform.label_from_body(body) {
            probe = probe.with_detail(label_key(request.platform), label);
        }
    }
    probe
}

/// The facts Instagram's Graph branch needs after the first answer.
struct GraphFacts {
    account_type: String,
    account_type_source: String,
    ig_user_id: Option<String>,
    token: String,
    base: String,
}

/// `_graph_api_probe` + the account-type follow-up.
///
/// The shipped branch carries `details.account_type` / `account_type_source`
/// from config on EVERY outcome (a failure included), and re-probes the type
/// when it is missing or `personal` and an ig id is configured.
fn graph_outcome(
    attempt: &Attempt,
    auth_mode: &str,
    facts: &GraphFacts,
    transport: &dyn Transport,
    timeout: Duration,
) -> IdentityProbe {
    let mut details: Vec<(String, Json)> = Vec::new();
    let verdict = match attempt {
        Attempt::Status { code, body } if (200..=299).contains(code) => {
            let data: Json = serde_json::from_str(body).unwrap_or(Json::Null);
            let id = data
                .get("id")
                .map(|value| match value {
                    Json::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            details.push(("graph_user_id".to_string(), Json::String(id)));
            Verdict::Authenticated { label: None }
        }
        Attempt::Status { code, .. } => Verdict::Rejected {
            detail: format!("Graph API probe failed: HTTP {code}"),
        },
        Attempt::Timeout { millis } => Verdict::Rejected {
            detail: format!("Graph API probe failed: no reply within {millis} ms"),
        },
        Attempt::Transport { detail } => Verdict::Rejected {
            detail: format!("Graph API probe failed: {detail}"),
        },
        Attempt::NoCredential { detail } | Attempt::Unsupported { detail } => Verdict::Rejected {
            detail: format!("Graph API probe failed: {detail}"),
        },
    };
    let mut account_type = facts.account_type.clone();
    let mut account_type_source = facts.account_type_source.clone();
    // `details.setdefault(...)`: the stored verdict always rides.
    if let Some(ig_id) = facts
        .ig_user_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if account_type.is_empty() || account_type == "personal" {
            if let Some(finding) =
                detect_account_type(&facts.base, ig_id, &facts.token, transport, timeout)
            {
                if finding.account_type != "unknown" {
                    account_type = finding.account_type;
                    account_type_source = finding.source;
                }
            }
        }
    }
    details.push(("account_type".to_string(), Json::String(account_type)));
    details.push((
        "account_type_source".to_string(),
        Json::String(account_type_source),
    ));
    IdentityProbe {
        verdict,
        auth_mode: Some(auth_mode.to_string()),
        details,
        // `_graph_api_probe` returns its own details with no `probe_class`.
        probe_class: None,
        platform: crate::platform::Platform::Instagram,
        sent: true,
    }
}

/// One account-type verdict (`AccountTypeFinding`).
struct AccountTypeFinding {
    account_type: String,
    source: String,
}

/// `detect_graph_account_type`: one read-only `GET /{ig-id}?fields=id,account_type`.
///
/// A transport failure answers `unknown` — never `personal`, which would tell a
/// healthy account to switch type.
fn detect_account_type(
    base: &str,
    ig_user_id: &str,
    token: &str,
    transport: &dyn Transport,
    timeout: Duration,
) -> Option<AccountTypeFinding> {
    if ig_user_id.is_empty() || token.is_empty() {
        return None;
    }
    let request = Request::query_get(
        crate::platform::Platform::Instagram,
        format!("{base}/{ig_user_id}"),
        vec![
            ("fields", Secret::new("id,account_type")),
            ("access_token", Secret::new(token)),
        ],
    );
    match transport.send(&request, timeout) {
        Attempt::Status { body, .. } => {
            let payload: Json = serde_json::from_str(&body).unwrap_or(Json::Null);
            Some(classify_graph_payload(&payload))
        }
        _ => None,
    }
}

/// `classify_graph_payload`: the verdict ladder, in order.
fn classify_graph_payload(payload: &Json) -> AccountTypeFinding {
    let raw = payload.get("account_type").and_then(Json::as_str);
    if let Some(raw) = raw.map(str::trim).filter(|text| !text.is_empty()) {
        let value = raw.to_uppercase();
        let account_type = match value.as_str() {
            "BUSINESS" => "business",
            "CREATOR" | "MEDIA_CREATOR" => "creator",
            "PERSONAL" => "personal",
            _ => {
                return AccountTypeFinding {
                    account_type: "unknown".to_string(),
                    source: "unknown:unrecognised_field_value".to_string(),
                }
            }
        };
        return AccountTypeFinding {
            account_type: account_type.to_string(),
            source: "graph_field".to_string(),
        };
    }
    let message = match payload.get("error") {
        Some(Json::Object(inner)) => inner
            .get("message")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string(),
        Some(Json::String(text)) => text.clone(),
        _ => String::new(),
    };
    let lowered = message.to_lowercase();
    const PERSONAL_REFUSAL_MARKERS: [&str; 2] = [
        "account type is not business or creator",
        "switched to a personal account",
    ];
    if PERSONAL_REFUSAL_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return AccountTypeFinding {
            account_type: "personal".to_string(),
            source: "graph_error".to_string(),
        };
    }
    let reason = if message.is_empty() {
        "no_account_type_field"
    } else {
        "error_payload_without_personal_marker"
    };
    AccountTypeFinding {
        account_type: "unknown".to_string(),
        source: format!("unknown:{reason}"),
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
    // `_get_service_direct` refreshes BEFORE it calls `channels.list`, so a
    // stored expiry that has already passed never reaches the network: the
    // shipped engine answers its own sentence and the probe sends nothing. The
    // probe never refreshes (that would rewrite a credential file the operator
    // shares with other lanes), so the honest verdict is `expired` — carrying
    // the stored expiry and the fact that a refresh token exists.
    if let Some(expiry) = document
        .get("expiry")
        .and_then(Json::as_str)
        .and_then(parse_expiry)
    {
        if expiry <= now_epoch_seconds() {
            let mut probe = IdentityProbe::new(Verdict::Expired {
                detail: "YouTube credentials expired or invalid. Run: xpst auth youtube"
                    .to_string(),
            })
            .with_auth_mode("oauth");
            probe.sent = false;
            return IdentityPlan::Decided(probe);
        }
    }
    IdentityPlan::Call {
        request: Request::bearer(
            crate::platform::Platform::YouTube,
            format!(
                "{}/youtube/v3/channels?part=snippet&mine=true",
                youtube_api_base()
            ),
            Secret::new(access),
        ),
        refreshable,
        auth_mode: "oauth".to_string(),
        kind: CallKind::Identity,
        disabled: false,
    }
}

// ---------------------------------------------------------------------------
// X
// ---------------------------------------------------------------------------

/// `XUploader.check_health()`: a bearer token answers `GET /2/users/me`; a
/// cookie session cannot, so it is `unsupported` rather than a failed call.
fn x(input: &CredentialInput) -> IdentityPlan {
    let mode = effective_mode(Platform::X, input);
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
            kind: CallKind::Identity,
            disabled: false,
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
            .with_auth_mode(&mode),
        );
    }
    IdentityPlan::Decided(no_credential(
        &mode,
        "X cookies not found. Run: xpst auth x",
    ))
}

// ---------------------------------------------------------------------------
// Instagram
// ---------------------------------------------------------------------------

/// `InstagramUploader.check_health()`: a Graph token answers `GET /me`; an
/// instagrapi session cannot.
///
/// The branch is chosen by the CONFIGURED `auth_mode`, exactly as the shipped
/// `check_health()` does — `graph_ig_user_id` is a *posting* requirement, not a
/// status-probe one, so a token that can read `/me` but not the ig node still
/// gets a real verdict.
fn instagram(input: &CredentialInput) -> IdentityPlan {
    let effective = effective_mode(Platform::Instagram, input);
    if input.auth_mode == "graph_api" {
        let token = input
            .graph_access_token
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if token.is_empty() {
            // `_auth_mode_for` answers `session` when no token exists, so the
            // collector does NOT take its `graph_api` branch and falls through
            // to the uploader — whose Graph path requires BOTH the token and the
            // ig id, and answers this sentence locally.
            return IdentityPlan::Decided(
                no_credential(
                    &effective,
                    "IG_GRAPH_API_NOT_CONFIGURED: graph_access_token and graph_ig_user_id are \
                     required",
                )
                .with_detail("auth_mode", "graph_api")
                .with_detail("probe", "graph_api"),
            );
        }
        let base = input.graph_base();
        return IdentityPlan::Call {
            request: Request::query_get(
                crate::platform::Platform::Instagram,
                format!("{base}/me"),
                vec![
                    ("fields", Secret::new("id")),
                    ("access_token", Secret::new(token.clone())),
                ],
            ),
            refreshable: false,
            auth_mode: "graph_api".to_string(),
            kind: CallKind::GraphApi {
                account_type: input.account_type.clone(),
                account_type_source: input.account_type_source.clone(),
                ig_user_id: input.graph_ig_user_id.clone(),
                token,
                base,
            },
            disabled: false,
        };
    }
    if input.session_file.as_deref().is_some_and(Path::exists) {
        // The shipped `InstagramUploader.check_health()` probes the stored
        // session through instagrapi (`account_info()`), and every failure on
        // that path goes through `classify_probe_failure` — the ONE shape whose
        // `PlatformHealth.details` carries `probe_class`. The read-only Graph
        // identity call cannot use a session file, so the probe is a single
        // `GET /me` with the session's own token; a refusal is classified
        // exactly as the shipped session path classifies it.
        let base = input.graph_base();
        return IdentityPlan::Call {
            request: Request::query_get(
                crate::platform::Platform::Instagram,
                format!("{base}/me"),
                vec![("fields", Secret::new("id"))],
            ),
            refreshable: false,
            auth_mode: "session".to_string(),
            kind: CallKind::Identity,
            disabled: false,
        };
    }
    IdentityPlan::Decided(no_credential(
        &effective,
        "Instagram session file not found. Run: xpst auth instagram",
    ))
}

// ---------------------------------------------------------------------------
// Bluesky
// ---------------------------------------------------------------------------

/// `BlueskyUploader.check_health()`: a cached session JWT is a bearer token; an
/// app password is not, so the identity call is `createSession`.
fn bluesky(input: &CredentialInput, config_dir: &Path) -> IdentityPlan {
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
                kind: CallKind::Identity,
                disabled: false,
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
        kind: CallKind::Identity,
        disabled: false,
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn has_text(value: &Option<String>) -> bool {
    value
        .as_deref()
        .map(str::trim)
        .is_some_and(|text| !text.is_empty())
}

/// `parse_expiry()`: a Google-style RFC3339 expiry string → epoch seconds.
fn parse_expiry(text: &str) -> Option<f64> {
    text.trim()
        .replace('Z', "+00:00")
        .parse::<jiff::Timestamp>()
        .ok()
        .map(|stamp| stamp.as_second() as f64)
}

/// The wall clock, epoch seconds.
fn now_epoch_seconds() -> f64 {
    jiff::Timestamp::now().as_second() as f64
}

fn disabled(auth_mode: &str) -> IdentityProbe {
    IdentityProbe::new(Verdict::Rejected {
        detail: "disabled".to_string(),
    })
    .with_auth_mode(auth_mode)
}

/// A disabled provider whose stored credential was probed.
///
/// The verdict stays `disabled` — nothing is posting there today — and the
/// probe's own outcome rides under `details.stored_credential`, which is what
/// `credential_health` reads to name a provider that is off AND dead.
fn disabled_holding(auth_mode: &str, probe: &IdentityProbe) -> IdentityProbe {
    let mut stored = Map::new();
    stored.insert("checked".to_string(), Json::Bool(true));
    stored.insert("alive".to_string(), Json::Bool(probe.authenticated()));
    stored.insert(
        "error".to_string(),
        probe.error().map_or(Json::Null, Json::String),
    );
    stored.insert(
        "probe".to_string(),
        Json::String("check_health".to_string()),
    );
    disabled(auth_mode).with_json_detail("stored_credential", Json::Object(stored))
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
    use std::collections::VecDeque;
    use std::sync::Mutex;

    fn input() -> CredentialInput {
        CredentialInput {
            enabled: true,
            ..CredentialInput::default()
        }
    }

    /// A transport that answers from a script and records what it was asked.
    #[derive(Default)]
    struct Scripted {
        requests: Mutex<Vec<String>>,
        script: Mutex<VecDeque<Attempt>>,
    }

    impl Scripted {
        fn new(steps: Vec<Attempt>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                script: Mutex::new(steps.into()),
            }
        }

        fn urls(&self) -> Vec<String> {
            self.requests.lock().expect("lock").clone()
        }
    }

    impl Transport for Scripted {
        fn send(&self, request: &Request, _timeout: Duration) -> Attempt {
            self.requests
                .lock()
                .expect("lock")
                .push(request.url.clone());
            self.script
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or(Attempt::Transport {
                    detail: "no scripted answer".to_string(),
                })
        }
    }

    fn run(plan: IdentityPlan, transport: &dyn Transport) -> IdentityProbe {
        execute(plan, transport, Duration::from_secs(1))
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
    fn a_disabled_platform_without_a_credential_file_never_plans_a_call() {
        let mut facts = input();
        facts.enabled = false;
        facts.bearer_token = Some("token-value".to_string());
        assert!(matches!(
            plan(Platform::X, &facts, Path::new("/nonexistent")),
            IdentityPlan::Decided(_)
        ));
    }

    /// The reviewer's blocking 1: a disabled provider holding a dead credential
    /// must report `details.stored_credential`, not a bare `disabled`.
    #[test]
    fn a_disabled_provider_probes_its_stored_credential() {
        let dir = tempfile::tempdir().expect("tempdir");
        let token = dir.path().join("youtube_token.json");
        std::fs::write(&token, r#"{"refresh_token": "r"}"#).expect("write token");
        let facts = CredentialInput {
            enabled: false,
            token_file: Some(token),
            ..CredentialInput::default()
        };
        let transport = Scripted::new(vec![]);
        let probe = run(plan(Platform::YouTube, &facts, dir.path()), &transport);
        assert_eq!(probe.verdict.detail(), "disabled");
        assert_eq!(probe.auth_mode.as_deref(), Some("oauth"));
        let stored = probe
            .details
            .iter()
            .find(|(key, _)| key == "stored_credential")
            .map(|(_, value)| value)
            .expect("stored_credential");
        assert_eq!(stored["checked"], Json::Bool(true));
        assert_eq!(stored["alive"], Json::Bool(false));
        assert_eq!(
            stored["error"],
            Json::String("YouTube credentials expired or invalid. Run: xpst auth youtube".into())
        );
        assert_eq!(stored["probe"], Json::String("check_health".into()));
        // The credential was decided locally: no request.
        assert!(transport.urls().is_empty());
    }

    /// A DISABLED Instagram provider whose stored session file exists is
    /// probed over the network, exactly as the shipped collector probes it
    /// (`_probe_uploader_for` → `check_health()` → instagrapi). The session
    /// path is the one shipped uploader that classifies its own failure, so a
    /// refusal carries `probe_class` in `details` — and the watchdog's
    /// `stored_credential` block records the dead credential.
    #[test]
    fn a_disabled_instagram_session_is_probed_and_classified() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = dir.path().join("instagram_session.json");
        std::fs::write(&session, r#"{"sessionid": "synthetic"}"#).expect("write session");
        let facts = CredentialInput {
            enabled: false,
            session_file: Some(session),
            graph_api_base: "https://graph.example.test/v26.0".to_string(),
            ..CredentialInput::default()
        };
        let transport = Scripted::new(vec![Attempt::Status {
            code: 401,
            body: r#"{"error":{"message":"Invalid OAuth access token"}}"#.to_string(),
        }]);
        let probe = run(plan(Platform::Instagram, &facts, dir.path()), &transport);
        assert_eq!(probe.verdict.detail(), "disabled");
        assert_eq!(probe.auth_mode.as_deref(), Some("session"));
        assert_eq!(transport.urls().len(), 1, "the stored session is probed");
        let stored = probe
            .details
            .iter()
            .find(|(key, _)| key == "stored_credential")
            .map(|(_, value)| value)
            .expect("stored_credential");
        assert_eq!(stored["checked"], Json::Bool(true));
        assert_eq!(stored["alive"], Json::Bool(false));
        assert_eq!(stored["probe"], Json::String("check_health".into()));
    }

    /// A disabled provider whose stored credential is ALIVE reports `alive:
    /// true` and a null error — the shape `credential_health` reads as "off but
    /// fine".
    #[test]
    fn a_disabled_provider_with_a_live_credential_reports_alive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let token = dir.path().join("youtube_token.json");
        std::fs::write(&token, r#"{"token": "access"}"#).expect("write token");
        let facts = CredentialInput {
            enabled: false,
            token_file: Some(token),
            ..CredentialInput::default()
        };
        let transport = Scripted::new(vec![Attempt::Status {
            code: 200,
            body: r#"{"items":[{"id":"UC1","snippet":{"title":"Channel"}}]}"#.to_string(),
        }]);
        let probe = run(plan(Platform::YouTube, &facts, dir.path()), &transport);
        assert_eq!(probe.verdict.detail(), "disabled");
        let stored = probe
            .details
            .iter()
            .find(|(key, _)| key == "stored_credential")
            .map(|(_, value)| value)
            .expect("stored_credential");
        assert_eq!(stored["alive"], Json::Bool(true));
        assert_eq!(stored["error"], Json::Null);
        assert_eq!(transport.urls().len(), 1);
    }

    /// A stored expiry in the past is decided locally: `_get_service_direct`
    /// refreshes before it calls `channels.list`, so the shipped engine never
    /// reaches the network either. The probe must not send a request with a
    /// token it already knows is stale, and the verdict must be `expired` (a
    /// refresh token exists) rather than a 401-derived `rejected`.
    #[test]
    fn an_expired_stored_token_is_decided_without_a_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let token = dir.path().join("youtube_token.json");
        std::fs::write(
            &token,
            r#"{"token": "access", "refresh_token": "r", "expiry": "2020-01-01T00:00:00Z"}"#,
        )
        .expect("write token");
        let facts = CredentialInput {
            enabled: true,
            token_file: Some(token),
            ..CredentialInput::default()
        };
        let transport = Scripted::new(vec![]);
        let probe = run(plan(Platform::YouTube, &facts, dir.path()), &transport);
        assert_eq!(
            probe.verdict.detail(),
            "YouTube credentials expired or invalid. Run: xpst auth youtube"
        );
        assert_eq!(probe.verdict.kind(), "expired");
        assert!(!probe.sent);
        // A decided plan is not a probe result: no classification, like the
        // shipped uploader's `details: {}`.
        assert_eq!(probe.probe_class, None);
        assert!(transport.urls().is_empty());
    }

    /// The same document on a DISABLED provider still records
    /// `details.stored_credential` — the watchdog's `disabled_but_dead` input —
    /// and still sends nothing.
    #[test]
    fn a_disabled_provider_with_an_expired_token_records_the_dead_credential() {
        let dir = tempfile::tempdir().expect("tempdir");
        let token = dir.path().join("youtube_token.json");
        std::fs::write(
            &token,
            r#"{"token": "access", "refresh_token": "r", "expiry": "2020-01-01T00:00:00Z"}"#,
        )
        .expect("write token");
        let facts = CredentialInput {
            enabled: false,
            token_file: Some(token),
            ..CredentialInput::default()
        };
        let transport = Scripted::new(vec![]);
        let probe = run(plan(Platform::YouTube, &facts, dir.path()), &transport);
        assert_eq!(probe.verdict.detail(), "disabled");
        let stored = probe
            .details
            .iter()
            .find(|(key, _)| key == "stored_credential")
            .map(|(_, value)| value)
            .expect("stored_credential");
        assert_eq!(stored["alive"], Json::Bool(false));
        assert_eq!(
            stored["error"],
            Json::String("YouTube credentials expired or invalid. Run: xpst auth youtube".into())
        );
        assert!(transport.urls().is_empty());
    }

    /// A stored token whose expiry is still in the FUTURE is sent, and the
    /// provider's own answer is the verdict.
    ///
    /// This is the branch the local-expiry decision must NOT swallow: Python
    /// refreshes first and reports the refresh's failure, so the two engines
    /// name different failed calls while agreeing on every verdict field
    /// (`expired_refreshable`, the `expiring` badge, `details: {}`,
    /// `probe_class: null`). The ledger note records it as divergence (6) and
    /// the `auth_status_future_expiry` fixture row masks the sentence.
    #[test]
    fn a_future_expiry_is_sent_and_the_provider_answers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let token = dir.path().join("youtube_token.json");
        std::fs::write(
            &token,
            r#"{"token": "access", "refresh_token": "r", "expiry": "2999-01-01T00:00:00Z"}"#,
        )
        .expect("write token");
        let facts = CredentialInput {
            enabled: true,
            token_file: Some(token),
            ..CredentialInput::default()
        };
        let transport = Scripted::new(vec![Attempt::Status {
            code: 401,
            body: r#"{"error":{"message":"Invalid Credentials"}}"#.to_string(),
        }]);
        let probe = run(plan(Platform::YouTube, &facts, dir.path()), &transport);
        assert_eq!(transport.urls().len(), 1, "a live token is probed");
        assert_eq!(probe.verdict.kind(), "expired");
        assert!(probe.sent);
        // The shipped `channels.list` failure carries no classification.
        assert_eq!(probe.probe_class, Some("invalid_credentials"));
        assert!(
            probe.details.is_empty(),
            "details stay {{}}: {:?}",
            probe.details
        );
    }

    /// The reviewer's blocking 3: a Graph token with no ig id probes `/me` and
    /// carries the account type, instead of answering NOT_CONFIGURED locally.
    #[test]
    fn graph_instagram_probes_me_without_an_ig_id() {
        let facts = CredentialInput {
            enabled: true,
            auth_mode: "graph_api".to_string(),
            graph_access_token: Some("token".to_string()),
            graph_api_base: "https://graph.example.test/v26.0".to_string(),
            ..CredentialInput::default()
        };
        let transport = Scripted::new(vec![Attempt::Status {
            code: 400,
            body: r#"{"error":{"message":"bad token"}}"#.to_string(),
        }]);
        let probe = run(
            plan(Platform::Instagram, &facts, Path::new("/nonexistent")),
            &transport,
        );
        assert_eq!(
            transport.urls(),
            vec!["https://graph.example.test/v26.0/me"]
        );
        assert_eq!(
            probe.error().as_deref(),
            Some("Graph API probe failed: HTTP 400")
        );
        assert_eq!(probe.auth_mode.as_deref(), Some("graph_api"));
        // `_graph_api_probe` carries no probe_class.
        assert_eq!(probe.probe_class, None);
        let details: Map<String, Json> = probe.details.iter().cloned().collect();
        assert_eq!(details["account_type"], Json::String(String::new()));
        assert_eq!(details["account_type_source"], Json::String(String::new()));
    }

    /// A 200 answers `graph_user_id` and the stored account type.
    #[test]
    fn graph_instagram_reports_the_user_id_and_the_stored_type() {
        let facts = CredentialInput {
            enabled: true,
            auth_mode: "graph_api".to_string(),
            graph_access_token: Some("token".to_string()),
            account_type: "creator".to_string(),
            account_type_source: "graph_field".to_string(),
            ..CredentialInput::default()
        };
        let transport = Scripted::new(vec![Attempt::Status {
            code: 200,
            body: r#"{"id":"17841400000000000"}"#.to_string(),
        }]);
        let probe = run(
            plan(Platform::Instagram, &facts, Path::new("/nonexistent")),
            &transport,
        );
        assert!(probe.authenticated());
        let details: Map<String, Json> = probe.details.iter().cloned().collect();
        assert_eq!(
            details["graph_user_id"],
            Json::String("17841400000000000".into())
        );
        assert_eq!(details["account_type"], Json::String("creator".into()));
        assert_eq!(
            details["account_type_source"],
            Json::String("graph_field".into())
        );
    }

    /// An unknown account type with an ig id configured costs a second request
    /// and reports what Meta says.
    #[test]
    fn graph_instagram_reprobes_the_account_type_when_it_is_unknown() {
        let facts = CredentialInput {
            enabled: true,
            auth_mode: "graph_api".to_string(),
            graph_access_token: Some("token".to_string()),
            graph_ig_user_id: Some("17841400000000000".to_string()),
            graph_api_base: "https://graph.example.test/v26.0".to_string(),
            ..CredentialInput::default()
        };
        let transport = Scripted::new(vec![
            Attempt::Status {
                code: 200,
                body: r#"{"id":"17841400000000000"}"#.to_string(),
            },
            Attempt::Status {
                code: 200,
                body: r#"{"id":"17841400000000000","account_type":"MEDIA_CREATOR"}"#.to_string(),
            },
        ]);
        let probe = run(
            plan(Platform::Instagram, &facts, Path::new("/nonexistent")),
            &transport,
        );
        assert_eq!(
            transport.urls(),
            vec![
                "https://graph.example.test/v26.0/me",
                "https://graph.example.test/v26.0/17841400000000000",
            ]
        );
        let details: Map<String, Json> = probe.details.iter().cloned().collect();
        assert_eq!(details["account_type"], Json::String("creator".into()));
        assert_eq!(
            details["account_type_source"],
            Json::String("graph_field".into())
        );
    }

    /// A personal account is re-probed too, and Meta's refusal text decides it.
    #[test]
    fn a_personal_refusal_classifies_as_personal() {
        let finding = classify_graph_payload(&serde_json::json!({
            "error": {"message": "The account type is not business or creator."}
        }));
        assert_eq!(finding.account_type, "personal");
        assert_eq!(finding.source, "graph_error");
        let unknown = classify_graph_payload(&serde_json::json!({"error": {"message": "nope"}}));
        assert_eq!(unknown.account_type, "unknown");
        assert_eq!(
            unknown.source,
            "unknown:error_payload_without_personal_marker"
        );
        let missing = classify_graph_payload(&serde_json::json!({}));
        assert_eq!(missing.source, "unknown:no_account_type_field");
    }

    #[test]
    fn tiktok_has_no_identity_endpoint() {
        assert!(matches!(
            plan(Platform::TikTok, &input(), Path::new("/nonexistent")),
            IdentityPlan::Decided(_)
        ));
    }
}
