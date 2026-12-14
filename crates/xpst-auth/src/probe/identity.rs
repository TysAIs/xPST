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

use crate::credentials::CredentialStore;
use crate::Platform;
use serde_json::{Map, Value as Json};

use crate::probe::classify::{classify, Attempt, Context, Verdict};
use crate::probe::platform::{Method, Request};
use crate::probe::secret::Secret;
use crate::probe::transport::Transport;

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

/// The X API base (`https://api.twitter.com`).
///
/// `XPST_X_API_BASE` overrides it, the same way `XPST_GRAPH_API_BASE` and
/// `XPST_YOUTUBE_API_BASE` override their hosts: a parity row whose probe SENDS
/// a request points it at a loopback port that refuses the connection, so the
/// request never leaves the machine and the row is a property of the engine
/// rather than of the runner's network.
///
/// The shipped engine hardcodes `https://api.twitter.com` with no override, so
/// this variable is a Rust-only test seam — the same shape as
/// `XPST_YOUTUBE_API_BASE`, which Python also does not read. An empty value is
/// unset.
#[must_use]
pub fn x_api_base() -> String {
    let override_base = std::env::var("XPST_X_API_BASE").unwrap_or_default();
    let trimmed = override_base.trim();
    if trimmed.is_empty() {
        "https://api.twitter.com".to_string()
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
    pub platform: crate::probe::platform::Platform,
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
            platform: crate::probe::platform::Platform::Mastodon,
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
        self.platform == crate::probe::platform::Platform::Instagram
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
    /// The OAuth 1.0a user-context quartet (`accounts.x.api_key`,
    /// `api_secret`, `access_token`, `access_token_secret`).
    ///
    /// `xpst connect x` writes this quartet, and `_check_health_api_v2` signs
    /// `GET /2/users/me` with it when no bearer token exists.
    pub oauth1: Option<Box<crate::probe::platform::OAuth1Credential>>,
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
    /// `BlueskyUploader.check_health()`: its own sentence ladder, and
    /// `details={"auth_mode": "app_password"}` on every failure path.
    Bluesky,
    /// `XUploader._check_health_api_v2()`: its own sentence ladder, and
    /// `details={"auth_mode": "api_v2", "probe": "api_v2"}` on every path.
    XApiV2,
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
                CallKind::Bluesky => bluesky_outcome(&attempt, &auth_mode),
                CallKind::XApiV2 => x_api_v2_outcome(&attempt, &request.url, &auth_mode),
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
        platform: crate::probe::platform::Platform::Instagram,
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
        crate::probe::platform::Platform::Instagram,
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
fn label_key(platform: crate::probe::platform::Platform) -> &'static str {
    match platform {
        crate::probe::platform::Platform::YouTube => "channel_name",
        crate::probe::platform::Platform::X => "username",
        crate::probe::platform::Platform::Instagram => "username",
        crate::probe::platform::Platform::Bluesky => "handle",
        // Mastodon never reaches here: it is decided offline in this slice.
        crate::probe::platform::Platform::Mastodon => "username",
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
            crate::probe::platform::Platform::YouTube,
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

/// `XUploader.check_health()`: a bearer token answers `GET /2/users/me`; the
/// OAuth 1.0a quartet signs the same call; a cookie session cannot, so it is
/// `unsupported` rather than a failed call.
///
/// `_check_health_api_v2` accepts **either** a bearer token **or** the full
/// quartet (`api_key`, `api_secret`, `access_token`, `access_token_secret`) and
/// probes `GET /2/users/me` with `AsyncOAuth1Client` when only the quartet is
/// present. `xpst connect x` writes exactly that quartet, so this is the shape a
/// real X account has — reporting it `X_API_V2_NOT_CONFIGURED` would be a false
/// sentence about four configured credentials.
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
                crate::probe::platform::Platform::X,
                format!("{}/2/users/me", x_api_base()),
                Secret::new(token),
            ),
            refreshable: false,
            auth_mode: "api_v2".to_string(),
            kind: CallKind::XApiV2,
            disabled: false,
        };
    }
    if input.auth_mode == "api_v2" {
        // `XUploader._check_health_api_v2`: no bearer AND no OAuth1 quartet.
        if let Some(quartet) = input.oauth1.as_ref().filter(|q| q.is_complete()) {
            return IdentityPlan::Call {
                request: Request::oauth1_get(
                    crate::probe::platform::Platform::X,
                    format!("{}/2/users/me", x_api_base()),
                    (**quartet).clone(),
                ),
                refreshable: false,
                auth_mode: "api_v2".to_string(),
                kind: CallKind::XApiV2,
                disabled: false,
            };
        }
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
                crate::probe::platform::Platform::Instagram,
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
                crate::probe::platform::Platform::Instagram,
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
///
/// Two shipped details this reproduces exactly:
///
/// * **`details` always carries `auth_mode: "app_password"`** — every failure
///   path in `check_health()` (`src/xpst/platforms/bluesky.py:705,713,723,731,738`)
///   returns `details={"auth_mode": "app_password"}`, so a Bluesky failure is
///   never `details: {}` the way a YouTube or X failure is.
/// * **The service host is the configured one.** `BlueskyUploader.service` is
///   `_service_base(config.bluesky.service)`, so a self-hosted PDS is probed at
///   its own host, not at `bsky.social`.
///
/// The failure sentences are the uploader's own: `createSession` answers a
/// 400/401 with an AT Protocol error envelope, which `_create_session` turns
/// into `BLUESKY_AUTH_FAILED: …` (a `ValueError`, reported verbatim) or
/// `BLUESKY_SESSION_ERROR: …` (a `RuntimeError`, reported with the
/// `BLUESKY_HEALTH_ERROR: ` prefix `check_health()` adds). A transport failure
/// is `BLUESKY_HEALTH_ERROR: <httpx text>`.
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
    let service = bluesky_service(input);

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
                    crate::probe::platform::Platform::Bluesky,
                    format!("{service}/xrpc/com.atproto.server.getSession"),
                    Secret::new(access),
                ),
                refreshable: false,
                auth_mode: "app_password".to_string(),
                kind: CallKind::Bluesky,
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
            crate::probe::platform::Platform::Bluesky,
            format!("{service}/xrpc/com.atproto.server.createSession"),
            Secret::new(body),
        ),
        refreshable: false,
        auth_mode: "app_password".to_string(),
        kind: CallKind::Bluesky,
        disabled: false,
    }
}

/// `_service_base()`: the configured PDS, normalised to `scheme://host`.
///
/// An empty value falls back to `https://bsky.social`; a value without a scheme
/// gets `https://`; a trailing slash is dropped. `accounts.bluesky.service`
/// defaults to `https://bsky.social` in the shipped config, so this only
/// matters for a self-hosted PDS or an env override.
fn bluesky_service(input: &CredentialInput) -> String {
    let value = input
        .bluesky_service
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    if value.is_empty() {
        return "https://bsky.social".to_string();
    }
    let with_scheme = if value.contains("://") {
        value.to_string()
    } else {
        format!("https://{value}")
    };
    with_scheme.trim_end_matches('/').to_string()
}

/// `BlueskyUploader.check_health()`'s own verdict ladder.
///
/// `createSession`/`getSession` answers are read through `_error_envelope`
/// (`error` + `message`), and the two failure classes are distinct:
///
/// * a 400/401 whose `error` is `AuthenticationRequired`, `InvalidIdentifier`
///   or `InvalidPassword` is `BLUESKY_AUTH_FAILED: …` (a `ValueError`, so
///   `check_health()` reports it verbatim);
/// * anything else is `BLUESKY_SESSION_ERROR: …` (a `RuntimeError`, so
///   `check_health()` prefixes it with `BLUESKY_HEALTH_ERROR: `).
///
/// A transport failure is `BLUESKY_HEALTH_ERROR: <httpx text>`; a 2xx whose
/// body carries no `accessJwt` is `BLUESKY_SESSION_ERROR: createSession
/// returned no access token`.
fn bluesky_outcome(attempt: &Attempt, auth_mode: &str) -> IdentityProbe {
    let mut probe = match attempt {
        Attempt::Status { code, body } if (200..=299).contains(code) => {
            let has_token = serde_json::from_str::<Json>(body)
                .ok()
                .and_then(|json| {
                    json.get("accessJwt")
                        .and_then(Json::as_str)
                        .map(|token| !token.trim().is_empty())
                })
                .unwrap_or(false);
            if has_token {
                let label = crate::probe::platform::Platform::Bluesky.label_from_body(body);
                let mut probe = IdentityProbe::new(Verdict::Authenticated { label });
                probe.platform = crate::probe::platform::Platform::Bluesky;
                probe.sent = true;
                probe
            } else {
                rejected(
                    "BLUESKY_HEALTH_ERROR: BLUESKY_SESSION_ERROR: createSession returned no access token",
                )
            }
        }
        Attempt::Status { code, body } => {
            let (error, message) = error_envelope(body);
            let auth_refusal = matches!(code, 400 | 401)
                && matches!(
                    error.as_str(),
                    "AuthenticationRequired" | "InvalidIdentifier" | "InvalidPassword"
                );
            if auth_refusal {
                let detail = if message.is_empty() {
                    "no detail".to_string()
                } else {
                    message
                };
                rejected(&format!(
                    "BLUESKY_AUTH_FAILED: the PDS rejected this handle/app password \
                     ({error}: {detail}). Create a fresh app password in Bluesky Settings \
                     → App Passwords and run `xpst auth bluesky` again."
                ))
            } else {
                let suffix = if error.is_empty() && message.is_empty() {
                    String::new()
                } else {
                    format!(" ({error}: {message})")
                };
                rejected(&format!(
                    "BLUESKY_HEALTH_ERROR: BLUESKY_SESSION_ERROR: createSession answered HTTP {code}{suffix}"
                ))
            }
        }
        Attempt::Transport { detail } => rejected(&format!("BLUESKY_HEALTH_ERROR: {detail}")),
        Attempt::Timeout { millis } => rejected(&format!(
            "BLUESKY_HEALTH_ERROR: no reply within {millis} ms"
        )),
        Attempt::NoCredential { detail } | Attempt::Unsupported { detail } => {
            IdentityProbe::new(Verdict::NoCredential {
                detail: detail.clone(),
            })
        }
    };
    probe = probe.with_auth_mode(auth_mode);
    // Every Bluesky failure path carries `details={"auth_mode": "app_password"}`
    // (`src/xpst/platforms/bluesky.py:705,713,723,731,738`). The success path
    // carries `auth_mode`, `handle`, `did` and `service` instead.
    if !probe.authenticated() {
        probe = probe.with_detail("auth_mode", "app_password");
    }
    probe
}

/// `XUploader._check_health_api_v2()`'s own verdict ladder.
///
/// The shipped branch is not the generic classifier: it calls
/// `response.raise_for_status()`, reads `data = response.json().get("data", {})`,
/// requires `data["id"]`, and catches **every** exception into
/// `X API v2 health check failed: {truncate_error(str(exc))}`. So:
///
/// * a 2xx with a `data.id` is authenticated, and `details` carries `username`,
///   `name`, `user_id` (a string), `auth_mode` and `probe`;
/// * a 2xx without one is `X API v2 returned no user data`;
/// * a non-2xx is httpx's `HTTPStatusError` text, which is
///   `Client error '<code> <phrase>' for url '<url>'\nFor more information check:
///   https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/<code>`;
/// * a transport failure is httpx's `ConnectError` text (`All connection
///   attempts failed` for a refused connect).
///
/// `details` is `{"auth_mode": "api_v2", "probe": "api_v2"}` on every path,
/// success included — the one X shape that always carries details.
fn x_api_v2_outcome(attempt: &Attempt, url: &str, auth_mode: &str) -> IdentityProbe {
    let mut probe = match attempt {
        Attempt::Status { code, body } if (200..=299).contains(code) => {
            let data = serde_json::from_str::<Json>(body)
                .ok()
                .and_then(|json| json.get("data").cloned())
                .unwrap_or(Json::Null);
            let id = data.get("id").and_then(Json::as_str).unwrap_or_default();
            if id.is_empty() {
                rejected_x("X API v2 returned no user data")
            } else {
                let mut probe = IdentityProbe::new(Verdict::Authenticated {
                    label: data
                        .get("username")
                        .and_then(Json::as_str)
                        .map(str::to_string),
                });
                probe.platform = crate::probe::platform::Platform::X;
                probe.sent = true;
                probe = probe
                    .with_detail(
                        "username",
                        data.get("username")
                            .and_then(Json::as_str)
                            .unwrap_or_default(),
                    )
                    .with_detail(
                        "name",
                        data.get("name").and_then(Json::as_str).unwrap_or_default(),
                    )
                    .with_detail("user_id", id);
                probe
            }
        }
        Attempt::Status { code, body } => {
            // `raise_for_status()`: httpx's own sentence, which names the URL
            // and the MDN page for the status. `check_health()` then wraps it
            // in `truncate_error()`, so a long URL is cut on a word boundary
            // with the shipped `… [+N chars]` marker — the same bound the
            // Graph and Bluesky paths already apply.
            let phrase = http_reason_phrase(*code);
            let text = format!(
                "Client error '{code} {phrase}' for url '{url}'\nFor more information check: \
                 https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{code}"
            );
            let _ = body;
            rejected_x(&format!(
                "X API v2 health check failed: {}",
                truncate_error(&text)
            ))
        }
        Attempt::Transport { detail } => rejected_x(&format!(
            "X API v2 health check failed: {}",
            truncate_error(detail)
        )),
        Attempt::Timeout { millis } => rejected_x(&format!(
            "X API v2 health check failed: no reply within {millis} ms"
        )),
        Attempt::NoCredential { detail } | Attempt::Unsupported { detail } => {
            IdentityProbe::new(Verdict::NoCredential {
                detail: detail.clone(),
            })
        }
    };
    probe = probe
        .with_auth_mode(auth_mode)
        .with_detail("auth_mode", "api_v2")
        .with_detail("probe", "api_v2");
    probe
}

/// A `Rejected` probe for an X API v2 failure sentence.
fn rejected_x(detail: &str) -> IdentityProbe {
    let mut probe = IdentityProbe::new(Verdict::Rejected {
        detail: detail.to_string(),
    });
    probe.platform = crate::probe::platform::Platform::X;
    probe.sent = true;
    probe
}

/// The HTTP reason phrase httpx puts in `HTTPStatusError`'s text.
///
/// httpx reads it off the response's own status line, so it is the IANA
/// registered phrase for the code. Only the codes an identity endpoint can
/// answer are listed; an unknown one falls back to the empty phrase, which is
/// what a server sending no reason phrase produces.
fn http_reason_phrase(code: u16) -> &'static str {
    match code {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// `_error_envelope()`: the `error` / `message` pair from an AT Protocol body.
fn error_envelope(body: &str) -> (String, String) {
    match serde_json::from_str::<Json>(body) {
        Ok(Json::Object(map)) => (
            map.get("error")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
            map.get("message")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        _ => (String::new(), truncate_error(body)),
    }
}

/// `truncate_error()`: bound a message at 600 chars on a word boundary.
fn truncate_error(message: &str) -> String {
    const LIMIT: usize = 600;
    if message.chars().count() <= LIMIT {
        return message.to_string();
    }
    let cut: String = message.chars().take(LIMIT).collect();
    let boundary = cut.rfind(' ').filter(|index| *index > LIMIT / 2);
    let (kept, boundary) = match boundary {
        Some(index) => (cut[..index].to_string(), index),
        None => (cut, LIMIT),
    };
    let kept = kept.trim_end_matches([' ', ',', ';', ':']);
    format!("{kept}… [+{} chars]", message.chars().count() - boundary)
}

/// A `Rejected` probe for a Bluesky failure sentence.
fn rejected(detail: &str) -> IdentityProbe {
    let mut probe = IdentityProbe::new(Verdict::Rejected {
        detail: detail.to_string(),
    });
    probe.platform = crate::probe::platform::Platform::Bluesky;
    probe.sent = true;
    probe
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

    /// `xpst connect x` writes the OAuth 1.0a quartet and no bearer token, so
    /// this is the shape a real X account has. `_check_health_api_v2` signs
    /// `GET /2/users/me` with `AsyncOAuth1Client`; the Rust probe must do the
    /// same rather than answer `X_API_V2_NOT_CONFIGURED` about four configured
    /// credentials.
    #[test]
    fn an_oauth1_quartet_signs_the_identity_call() {
        let mut facts = input();
        facts.auth_mode = "api_v2".to_string();
        facts.oauth1 = Some(Box::new(crate::probe::platform::OAuth1Credential::new(
            "api-key",
            "api-secret",
            "access-token",
            "access-token-secret",
        )));
        let plan = plan(Platform::X, &facts, Path::new("/nonexistent"));
        match &plan {
            IdentityPlan::Call { request, kind, .. } => {
                assert_eq!(request.method, Method::Get);
                assert!(
                    request.bearer.is_none(),
                    "the quartet is not a bearer token"
                );
                assert!(
                    request.oauth1.is_some(),
                    "the quartet must ride the request"
                );
                assert!(matches!(kind, CallKind::XApiV2));
                assert!(request.url.ends_with("/2/users/me"), "{}", request.url);
            }
            other => panic!("expected a signed call, got {other:?}"),
        }
        // The quartet is a credential: it must not print.
        assert!(!format!("{plan:?}").contains("access-token-secret"));
    }

    /// An INCOMPLETE quartet is the shipped `X_API_V2_NOT_CONFIGURED` sentence,
    /// not a signed call — `all(getattr(...))` is false when one field is empty.
    #[test]
    fn an_incomplete_quartet_is_still_not_configured() {
        let mut facts = input();
        facts.auth_mode = "api_v2".to_string();
        facts.oauth1 = Some(Box::new(crate::probe::platform::OAuth1Credential::new(
            "api-key",
            "api-secret",
            "access-token",
            "",
        )));
        match plan(Platform::X, &facts, Path::new("/nonexistent")) {
            IdentityPlan::Decided(probe) => {
                assert_eq!(
                    probe.error().as_deref(),
                    Some("X_API_V2_NOT_CONFIGURED: API credentials are missing")
                );
            }
            other => panic!("expected a decided plan, got {other:?}"),
        }
    }

    /// `_check_health_api_v2` catches every exception into
    /// `X API v2 health check failed: {truncate_error(str(exc))}`, and its
    /// `details` is `{"auth_mode": "api_v2", "probe": "api_v2"}` on every path.
    #[test]
    fn an_x_api_v2_failure_carries_the_shipped_sentence_and_details() {
        let mut facts = input();
        facts.auth_mode = "api_v2".to_string();
        facts.bearer_token = Some("token-value".to_string());
        let transport = Scripted::new(vec![Attempt::Status {
            code: 401,
            body: r#"{"title":"Unauthorized"}"#.to_string(),
        }]);
        let probe = run(
            plan(Platform::X, &facts, Path::new("/nonexistent")),
            &transport,
        );
        let error = probe.error().expect("a failure sentence");
        assert!(
            error.starts_with(
                "X API v2 health check failed: Client error '401 Unauthorized' for url "
            ),
            "{error}"
        );
        assert!(error.contains("/2/users/me"), "{error}");
        assert!(
            error.contains("developer.mozilla.org/en-US/docs/Web/HTTP/Status/401"),
            "{error}"
        );
        let details: Vec<(&str, &Json)> = probe
            .details
            .iter()
            .map(|(key, value)| (key.as_str(), value))
            .collect();
        assert_eq!(
            details,
            vec![
                ("auth_mode", &Json::String("api_v2".to_string())),
                ("probe", &Json::String("api_v2".to_string())),
            ]
        );
    }

    /// `check_health()` wraps the exception text in `truncate_error()`, so a
    /// long URL is cut on a word boundary with the shipped `… [+N chars]`
    /// marker. Without the bound the Rust sentence would carry the whole URL
    /// where Python carries the head plus the marker — the same class of
    /// divergence as an invented `details` block.
    #[test]
    fn a_long_x_api_v2_failure_is_truncated_like_the_shipped_engine() {
        let mut facts = input();
        facts.auth_mode = "api_v2".to_string();
        facts.bearer_token = Some("token-value".to_string());
        // A URL long enough that httpx's `HTTPStatusError` text exceeds 600
        // characters, which is `truncate_error()`'s default limit.
        let long = format!("http://127.0.0.1:1/{}", "segment/".repeat(90));
        let transport = Scripted::new(vec![Attempt::Status {
            code: 401,
            body: r#"{"title":"Unauthorized"}"#.to_string(),
        }]);
        let probe = run(
            IdentityPlan::Call {
                request: Request::bearer(
                    crate::probe::platform::Platform::X,
                    long.clone(),
                    Secret::new("token-value"),
                ),
                refreshable: false,
                auth_mode: "api_v2".to_string(),
                kind: CallKind::XApiV2,
                disabled: false,
            },
            &transport,
        );
        let error = probe.error().expect("a failure sentence");
        assert!(
            error.ends_with(" chars]"),
            "the shipped marker is missing: {error}"
        );
        assert!(
            error.chars().count() < 700,
            "the sentence was not bounded: {} chars",
            error.chars().count()
        );
        assert!(!error.contains(&long), "the whole URL survived the bound");
    }

    /// A 2xx with `data.id` is authenticated and carries the four shipped
    /// detail keys; a 2xx without one is `X API v2 returned no user data`.
    #[test]
    fn an_x_api_v2_success_names_the_account_or_says_it_could_not() {
        let mut facts = input();
        facts.auth_mode = "api_v2".to_string();
        facts.bearer_token = Some("token-value".to_string());
        let transport = Scripted::new(vec![
            Attempt::Status {
                code: 200,
                body: r#"{"data":{"id":"42","username":"parityuser","name":"Parity User"}}"#
                    .to_string(),
            },
            Attempt::Status {
                code: 200,
                body: r#"{"data":{}}"#.to_string(),
            },
        ]);
        let ok = run(
            plan(Platform::X, &facts, Path::new("/nonexistent")),
            &transport,
        );
        assert!(ok.authenticated());
        assert_eq!(
            ok.details
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str().unwrap_or_default()))
                .collect::<Vec<_>>(),
            vec![
                ("username", "parityuser"),
                ("name", "Parity User"),
                ("user_id", "42"),
                ("auth_mode", "api_v2"),
                ("probe", "api_v2"),
            ]
        );
        let empty = run(
            plan(Platform::X, &facts, Path::new("/nonexistent")),
            &transport,
        );
        assert_eq!(
            empty.error().as_deref(),
            Some("X API v2 returned no user data")
        );
    }

    /// A self-hosted PDS is probed at its own host, not at `bsky.social`.
    /// `BlueskyUploader.service` is `_service_base(config.bluesky.service)`.
    #[test]
    fn a_self_hosted_pds_is_probed_at_its_own_host() {
        let mut facts = input();
        facts.bluesky_identifier = Some("someone.test".to_string());
        facts.bluesky_service = Some("https://pds.example.test/".to_string());
        let dir = tempfile::tempdir().expect("tempdir");
        let store = CredentialStore::new(dir.path());
        store
            .store("bluesky_app_password", "synthetic-app-password")
            .expect("seed app password");
        match plan(Platform::Bluesky, &facts, dir.path()) {
            IdentityPlan::Call { request, .. } => {
                assert_eq!(
                    request.url,
                    "https://pds.example.test/xrpc/com.atproto.server.createSession"
                );
            }
            other => panic!("expected a createSession call, got {other:?}"),
        }
    }

    /// `_service_base()`: no scheme gets `https://`, a trailing slash is
    /// dropped, and an empty value falls back to `https://bsky.social`.
    #[test]
    fn the_service_base_is_normalised_like_the_shipped_engine() {
        let cases = [
            (None, "https://bsky.social"),
            (Some(""), "https://bsky.social"),
            (Some("pds.example.test"), "https://pds.example.test"),
            (
                Some("https://pds.example.test/"),
                "https://pds.example.test",
            ),
            (Some("http://127.0.0.1:1"), "http://127.0.0.1:1"),
        ];
        for (configured, expected) in cases {
            let mut facts = input();
            facts.bluesky_service = configured.map(str::to_string);
            assert_eq!(
                bluesky_service(&facts),
                expected,
                "configured {configured:?}"
            );
        }
    }

    /// Every Bluesky failure path carries `details={"auth_mode":
    /// "app_password"}` (`src/xpst/platforms/bluesky.py:705,713,723,731,738`),
    /// and the sentences are the uploader's own: `BLUESKY_AUTH_FAILED` for a
    /// 400/401 with an auth error code, `BLUESKY_HEALTH_ERROR:
    /// BLUESKY_SESSION_ERROR` for anything else, and `BLUESKY_HEALTH_ERROR:
    /// <httpx text>` for a transport failure.
    #[test]
    fn every_bluesky_failure_carries_the_auth_mode_detail() {
        let mut facts = input();
        facts.bluesky_identifier = Some("someone.test".to_string());
        let dir = tempfile::tempdir().expect("tempdir");
        CredentialStore::new(dir.path())
            .store("bluesky_app_password", "synthetic-app-password")
            .expect("seed app password");
        let transport = Scripted::new(vec![
            Attempt::Status {
                code: 401,
                body: r#"{"error":"AuthenticationRequired","message":"bad password"}"#.to_string(),
            },
            Attempt::Status {
                code: 500,
                body: r#"{"error":"InternalServerError","message":"boom"}"#.to_string(),
            },
            Attempt::Transport {
                detail: "All connection attempts failed".to_string(),
            },
        ]);
        let expected = [
            "BLUESKY_AUTH_FAILED: the PDS rejected this handle/app password (AuthenticationRequired: bad password). Create a fresh app password in Bluesky Settings → App Passwords and run `xpst auth bluesky` again.",
            "BLUESKY_HEALTH_ERROR: BLUESKY_SESSION_ERROR: createSession answered HTTP 500 (InternalServerError: boom)",
            "BLUESKY_HEALTH_ERROR: All connection attempts failed",
        ];
        for sentence in expected {
            let probe = run(plan(Platform::Bluesky, &facts, dir.path()), &transport);
            assert_eq!(probe.error().as_deref(), Some(sentence));
            assert_eq!(
                probe.details,
                vec![(
                    "auth_mode".to_string(),
                    Json::String("app_password".to_string())
                )],
                "a Bluesky failure must carry details.auth_mode"
            );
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
    /// `probe_class: null`). The parity ledger (removed in M0.2) recorded it as
    /// divergence (6); the `auth_status_future_expiry` fixture row masks the
    /// sentence.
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
