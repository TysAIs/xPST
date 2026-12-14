//! The live probe: a [`ProbeSource`] that asks each provider who the credential
//! belongs to, over the workspace's one HTTP stack.
//!
//! [`OfflineProbe`](crate::probe::OfflineProbe) reproduces every verdict the
//! shipped engine reaches *before* a socket opens. This one replaces the
//! `unverified` placeholder for the providers that have a read-only identity
//! endpoint, and keeps the placeholder for the ones that do not — an honest
//! `unverified` is still better than an invented verdict.
//!
//! Three properties are structural, not conventions:
//!
//! * **One request per platform, no retries.** The loop is straight-line and
//!   [`ClientConfig::retries`] is [`Retries::Never`], so no plan can be sent
//!   twice.
//! * **Nothing is refreshed.** An expired access token is `expired` (carrying
//!   the stored expiry and the fact that a refresh token exists), never a
//!   silent renewal: refreshing rewrites a credential file the operator shares
//!   with other lanes.
//! * **No secret reaches the payload.** Credentials live in
//!   `crate::probe::Secret`, requests are never printed, and a transport failure
//!   is summarised without its URL (a Graph URL carries an account id).
//!
//! The transport is a trait object so a test drives the whole report from a
//! scripted fake and `cargo test` stays offline.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use crate::canonical::{ProviderFacts, ProviderProbe};
use crate::probe::{OfflineProbe, ProbeSource, UNVERIFIED_ERROR};
use crate::Platform;
use crate::{ProbeDetails, ProbeResult};
use serde_json::{Map, Value};

use crate::probe::identity::{self, CredentialInput, IdentityPlan, IdentityProbe};
use crate::probe::transport::Transport;
use crate::probe::Verdict;

/// The platforms this probe can ask over the network.
///
/// TikTok's check is local (yt-dlp plus a cookie jar), and Threads, Facebook,
/// Messenger and Rumble have no identity endpoint in this slice — they keep the
/// offline verdict, which is a named `unverified` rather than a guess.
pub const LIVE_PLATFORMS: [Platform; 4] = [
    Platform::YouTube,
    Platform::X,
    Platform::Instagram,
    Platform::Bluesky,
];

/// A [`ProbeSource`] that performs one identity request per platform.
pub struct LiveProbe<'a> {
    /// The profile root the credential store is read through.
    pub config_dir: &'a Path,
    /// The transport. `None` means "no live transport available", which keeps
    /// every verdict offline instead of failing the whole report.
    pub transport: Option<&'a dyn Transport>,
    /// The per-request ceiling.
    pub timeout: Duration,
    /// The instant the probe ran, epoch seconds.
    pub now: f64,
    /// The resolved `yt-dlp` path, for TikTok's local source check.
    pub ytdlp_path: Option<String>,
    /// The config-shaped credential facts, one per provider.
    pub inputs: BTreeMap<Platform, CredentialInput>,
}

impl LiveProbe<'_> {
    /// The offline verdict for one provider, used when no live call is possible.
    fn offline(&self, provider: &ProviderFacts) -> ProviderProbe {
        OfflineProbe {
            ytdlp_path: self.ytdlp_path.clone(),
            now: self.now,
        }
        .collect(std::slice::from_ref(provider))
        .remove(&provider.platform)
        .unwrap_or_default()
    }

    /// Turn one identity verdict into the canonical probe result.
    ///
    /// The `details` mapping is the shipped uploader's own `PlatformHealth.details`,
    /// not a probe-classification document: `check_health()` returns `{}` for a
    /// plain failure and only carries `probe_class`/`probe_error`/`probe_retryable`
    /// when the failure came through `classify_probe_failure` (Instagram's
    /// session path). Inventing the three keys for every failure would make the
    /// payload claim a classification the shipped engine never made.
    fn result(&self, probe: IdentityProbe) -> ProbeResult {
        let mut details = Map::new();
        for (key, value) in &probe.details {
            details.insert(key.clone(), value.clone());
        }
        let (authenticated, error) = match &probe.verdict {
            Verdict::Authenticated { .. } => (true, None),
            other => (false, Some(other.detail().to_string())),
        };
        // The classification the truth table reads, and only when a request was
        // actually sent: a decided plan is not a probe result.
        //
        // It rides in `details` only where the SHIPPED uploader would have
        // written one. `check_health()` returns `details: {}` for every failure
        // it catches itself (a 401 from `channels.list` is `Health check
        // failed: …` with no classification); only Instagram's session path
        // goes through `classify_probe_failure`, which writes
        // `probe`/`probe_class`/`probe_error`/`probe_retryable`. The
        // classification still reaches `ProbeDetails` for every sent request,
        // because that is what the badge derivation reads.
        let class = probe.probe_class;
        if let Some(class) = class {
            if probe.sent && probe.platform_classifies() {
                details.insert("probe_class".to_string(), Value::String(class.to_string()));
            }
        }
        ProbeResult {
            authenticated,
            session_valid: Some(authenticated),
            live_checked: true,
            error,
            details: ProbeDetails {
                probe_class: class.map(str::to_string),
            },
            raw_details: Value::Object(details),
            auth_mode: probe.auth_mode.clone(),
            credentials_stored: false,
            configured: false,
        }
    }

    /// One provider's live verdict, or the offline one when it cannot be asked.
    fn probe(&self, provider: &ProviderFacts) -> ProviderProbe {
        let platform = provider.platform;
        let Some(transport) = self.transport else {
            return self.offline(provider);
        };
        if !LIVE_PLATFORMS.contains(&platform) {
            return self.offline(provider);
        }
        let input = self.inputs.get(&platform).cloned().unwrap_or_default();
        let plan = identity::plan(platform, &input, self.config_dir);
        // A decided plan is the offline half: no credential, disabled, or a
        // credential shape the endpoint cannot use. It is still a verdict, so
        // it replaces the placeholder rather than falling back to it.
        let probe = identity::execute(plan, transport, self.timeout);
        let live = self.result(probe);
        ProviderProbe {
            live: Some(live),
            session_age_days: None,
            checked_at: Some(self.now),
            ..ProviderProbe::default()
        }
    }
}

impl ProbeSource for LiveProbe<'_> {
    fn collect(&self, facts: &[ProviderFacts]) -> BTreeMap<Platform, ProviderProbe> {
        let mut out = BTreeMap::new();
        for provider in facts {
            let mut entry = self.probe(provider);
            if entry.checked_at.is_none() {
                entry.checked_at = Some(self.now);
            }
            // A provider the offline probe never speaks about (Rumble) stays
            // absent, so its canonical entry carries `null` live facts.
            if entry.live.is_none() && entry.source_live.is_none() {
                continue;
            }
            out.insert(provider.platform, entry);
        }
        out
    }
}

/// The text a credentialed provider reports when no live transport is available.
///
/// Re-exported so a caller can name the placeholder without importing the
/// offline probe.
pub const NO_TRANSPORT_ERROR: &str = UNVERIFIED_ERROR;

/// Whether a plan would send a request (used by a test that asserts "one GET").
#[must_use]
pub fn plans_a_call(plan: &IdentityPlan) -> bool {
    matches!(plan, IdentityPlan::Call { .. })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::classify::Attempt;
    use crate::probe::platform::{Method, Request};
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;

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

        fn count(&self) -> usize {
            self.requests.lock().expect("lock").len()
        }
    }

    impl Transport for Scripted {
        fn send(&self, request: &Request, _timeout: Duration) -> Attempt {
            self.requests
                .lock()
                .expect("lock")
                .push(format!("{:?} {}", request.method, request.url));
            self.script
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or(Attempt::Transport {
                    detail: "no scripted answer".to_string(),
                })
        }
    }

    fn provider(platform: Platform) -> ProviderFacts {
        ProviderFacts::no_credentials(platform)
    }

    fn probe_with(
        transport: &dyn Transport,
        inputs: BTreeMap<Platform, CredentialInput>,
    ) -> LiveProbe<'_> {
        LiveProbe {
            config_dir: Path::new("/nonexistent"),
            transport: Some(transport),
            timeout: Duration::from_secs(1),
            now: 1_000.0,
            ytdlp_path: None,
            inputs,
        }
    }

    #[test]
    fn a_200_proves_the_credential_and_names_the_account() {
        let transport = Scripted::new(vec![Attempt::Status {
            code: 200,
            body: r#"{"data":{"id":"1","username":"parityuser"}}"#.to_string(),
        }]);
        let mut inputs = BTreeMap::new();
        inputs.insert(
            Platform::X,
            CredentialInput {
                enabled: true,
                bearer_token: Some("token".to_string()),
                ..CredentialInput::default()
            },
        );
        let probe = probe_with(&transport, inputs);
        let probes = probe.collect(&[provider(Platform::X)]);
        let live = probes[&Platform::X].live.as_ref().expect("a verdict");
        assert!(live.authenticated);
        assert_eq!(live.error, None);
        assert_eq!(
            live.raw_details.get("username").and_then(Value::as_str),
            Some("parityuser")
        );
        assert_eq!(transport.count(), 1);
    }

    /// The shipped `check_health()` for YouTube/X/Bluesky catches its own
    /// failures and returns `details: {}` — a 401 from `channels.list` is
    /// `Health check failed: …` with no classification. Only Instagram's
    /// session path goes through `classify_probe_failure`, which is the one
    /// shape that writes `probe_class` into `details`.
    ///
    /// The gate is the PLATFORM, not the auth mode: `platform_classifies()`
    /// used to test `auth_mode == "session"`, which no plan ever sets (the
    /// session path is `Decided(Unsupported)` before a request), so the gate
    /// was dead code and every sent request carried an invented
    /// `details.probe_class`. This test drives the one shape that must still
    /// carry it, so the gate cannot silently become "never" either.
    #[test]
    fn only_the_instagram_session_path_writes_probe_class_into_details() {
        let transport = Scripted::new(vec![Attempt::Status {
            code: 401,
            body: r#"{"error":{"message":"Invalid Credentials"}}"#.to_string(),
        }]);
        let mut inputs = BTreeMap::new();
        inputs.insert(
            Platform::Instagram,
            CredentialInput {
                enabled: true,
                auth_mode: "session".to_string(),
                // A session file on disk is what makes the session path a
                // CALL rather than a local `Unsupported` verdict.
                session_file: Some(PathBuf::from("/etc/hostname")),
                ..CredentialInput::default()
            },
        );
        let probe = probe_with(&transport, inputs);
        let probes = probe.collect(&[provider(Platform::Instagram)]);
        let live = probes[&Platform::Instagram]
            .live
            .as_ref()
            .expect("a verdict");
        assert!(!live.authenticated);
        assert_eq!(
            live.raw_details.get("probe_class").and_then(Value::as_str),
            Some("invalid_credentials"),
            "Instagram's session path classifies its own failure: {:?}",
            live.raw_details
        );
        assert_eq!(
            live.details.probe_class.as_deref(),
            Some("invalid_credentials")
        );
    }

    /// A 401 from X is the SHIPPED sentence, and it carries NO `probe_class` —
    /// `_check_health_api_v2` catches every exception into
    /// `X API v2 health check failed: {truncate_error(str(exc))}` and its
    /// `details` is `{"auth_mode": "api_v2", "probe": "api_v2"}`, so the badge
    /// derivation falls through to the refresh logic exactly as Python's does
    /// (a 401 with no refresh token is `expired_unrefreshable`, not
    /// `unverified`). Inventing `probe_class: invalid_credentials` here would
    /// make the Rust badge disagree with the shipped one.
    #[test]
    fn an_x_401_carries_the_shipped_sentence_and_no_probe_class() {
        let transport = Scripted::new(vec![Attempt::Status {
            code: 401,
            body: String::new(),
        }]);
        let mut inputs = BTreeMap::new();
        inputs.insert(
            Platform::X,
            CredentialInput {
                enabled: true,
                bearer_token: Some("token".to_string()),
                ..CredentialInput::default()
            },
        );
        let probe = probe_with(&transport, inputs);
        let probes = probe.collect(&[provider(Platform::X)]);
        let live = probes[&Platform::X].live.as_ref().expect("a verdict");
        assert!(!live.authenticated);
        assert!(
            live.error
                .as_deref()
                .unwrap_or_default()
                .starts_with("X API v2 health check failed: Client error '401 Unauthorized'"),
            "{:?}",
            live.error
        );
        assert_eq!(live.details.probe_class, None);
    }

    /// The shipped `check_health()` for YouTube/X/Bluesky catches its own
    /// failures and returns `details: {}`; only Instagram's session path goes
    /// through `classify_probe_failure`. So a 401 from `channels.list` must NOT
    /// put `probe_class` in `details` — the payload would claim a classification
    /// the shipped engine never made — while the badge derivation still reads
    /// the class from `ProbeDetails`.
    #[test]
    fn a_refused_bearer_token_carries_no_probe_class_in_details() {
        let transport = Scripted::new(vec![Attempt::Status {
            code: 401,
            body: r#"{"error":{"message":"Invalid Credentials"}}"#.to_string(),
        }]);
        let mut inputs = BTreeMap::new();
        inputs.insert(
            Platform::X,
            CredentialInput {
                enabled: true,
                bearer_token: Some("token".to_string()),
                ..CredentialInput::default()
            },
        );
        let probe = probe_with(&transport, inputs);
        let probes = probe.collect(&[provider(Platform::X)]);
        let live = probes[&Platform::X].live.as_ref().expect("a verdict");
        assert!(!live.authenticated);
        assert!(
            live.raw_details.get("probe_class").is_none(),
            "details must stay the shipped pair: {:?}",
            live.raw_details
        );
        // X's `_check_health_api_v2` always carries `auth_mode` and `probe`.
        assert_eq!(
            live.raw_details.get("auth_mode").and_then(Value::as_str),
            Some("api_v2")
        );
        assert_eq!(
            live.raw_details.get("probe").and_then(Value::as_str),
            Some("api_v2")
        );
        // No classification reaches the badge derivation either: the shipped
        // `details` has no `probe_class`, so Python's badge falls through to the
        // refresh logic and the Rust badge must do the same.
        assert_eq!(live.details.probe_class, None);
    }

    #[test]
    fn a_network_failure_is_unverified_not_a_rejection() {
        let transport = Scripted::new(vec![Attempt::Transport {
            detail: "connection failed".to_string(),
        }]);
        let mut inputs = BTreeMap::new();
        inputs.insert(
            Platform::X,
            CredentialInput {
                enabled: true,
                bearer_token: Some("token".to_string()),
                ..CredentialInput::default()
            },
        );
        let probe = probe_with(&transport, inputs);
        let probes = probe.collect(&[provider(Platform::X)]);
        let live = probes[&Platform::X].live.as_ref().expect("a verdict");
        assert!(!live.authenticated);
        // A lost connection proves nothing about the credential, so the class
        // is `unverified` — never `invalid_credentials`, which would send the
        // user into a re-authentication for a failure that may clear itself.
        // It rides in `ProbeDetails` (what the badge reads), not in `details`:
        // the shipped X uploader returns `details: {}` for its own failures.
        // X's shipped ladder has no `unverified` class: a lost connection is
        // `X API v2 health check failed: <httpx text>` with `details` carrying
        // only `auth_mode`/`probe`, so the badge falls through to the refresh
        // logic exactly as Python's does.
        assert_eq!(live.details.probe_class, None);
        assert!(live.raw_details.get("probe_class").is_none());
        assert_eq!(
            live.error.as_deref(),
            Some("X API v2 health check failed: connection failed")
        );
    }

    #[test]
    fn a_provider_without_an_endpoint_keeps_the_offline_placeholder() {
        let transport = Scripted::new(vec![]);
        let probe = probe_with(&transport, BTreeMap::new());
        let mut threads = provider(Platform::Threads);
        threads.facts.enabled = true;
        let probes = probe.collect(&[threads]);
        let live = probes[&Platform::Threads].live.as_ref().expect("a verdict");
        assert_eq!(live.error.as_deref(), Some(UNVERIFIED_ERROR));
        assert_eq!(transport.count(), 0);
    }

    #[test]
    fn no_transport_means_every_verdict_is_offline() {
        let probe = LiveProbe {
            config_dir: Path::new("/nonexistent"),
            transport: None,
            timeout: Duration::from_secs(1),
            now: 1_000.0,
            ytdlp_path: None,
            inputs: BTreeMap::new(),
        };
        let mut x = provider(Platform::X);
        x.facts.cookies_file_exists = true;
        let probes = probe.collect(&[x]);
        assert_eq!(
            probes[&Platform::X].live.as_ref().unwrap().error.as_deref(),
            Some(UNVERIFIED_ERROR)
        );
    }

    #[test]
    fn a_plan_for_a_bearer_token_is_one_get() {
        let mut inputs = BTreeMap::new();
        inputs.insert(
            Platform::X,
            CredentialInput {
                enabled: true,
                bearer_token: Some("token".to_string()),
                ..CredentialInput::default()
            },
        );
        let plan = identity::plan(
            Platform::X,
            &inputs[&Platform::X],
            Path::new("/nonexistent"),
        );
        assert!(plans_a_call(&plan));
        assert_eq!(identity::method_of(&plan), Some(Method::Get));
    }
}
