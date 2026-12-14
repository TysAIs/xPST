//! The live-publish guard: nothing reaches a real account by accident, and a
//! paused deployment publishes nothing at all.
//!
//! `run`, `watch`, `schedule run`, `backfill`, `failures retry`, `post` and the
//! MCP `xpst_run` / `xpst_backfill` / `xpst_failures_retry` / `xpst_post` all
//! publish to whatever profile they resolve. A bare `xpst run` therefore posts
//! to the operator's real accounts — which is exactly what happened during
//! tranche 7's review: a reviewer ran the binary to see the source half work and
//! a video went live on the real YouTube channel. The card's state-safety clause
//! ("nothing posts to a real account") was unenforced by the tree, and a
//! reviewer doing what the card's own DONE-WHEN list asks had no way to know.
//!
//! So every live surface is **off by default** and a live publish needs an
//! explicit, per-process switch:
//!
//! * `--dry-run` is always allowed — it plans and never publishes;
//! * `XPST_ALLOW_LIVE_PUBLISH=1` (the shipped `_TRUE_SPELLINGS` set) allows the
//!   live path;
//! * anything else refuses, before the source is fetched and before a plan is
//!   journalled, with a sentence that names the switch.
//!
//! **Why an environment variable and not a config key.** The switch is a
//! property of *this invocation* — a test, a CI row, a reviewer's probe — not of
//! the profile. A config key would have to be written into `~/.xpst/config.yaml`
//! (which the card forbids touching) and would then be inherited by every later
//! run. An env var is per-process, cannot leak into a profile, and is the same
//! shape the shipped engine already uses for `XPST_POSTING_PAUSED`.
//!
//! ## The pause is absolute, and it is asked FIRST
//!
//! `schedule.posting_paused` (or `XPST_POSTING_PAUSED=1`) means "this deployment
//! publishes nothing". It used to be consulted in exactly one place — the
//! manual deferral — and only after the posting window had already answered
//! "inside the window, publish". Two consequences, both real:
//!
//! * **Inside 08:00–23:00 the pause was ignored.** `defer_manual_post` returns
//!   `None` (publish) as soon as the window is open, so the pause check below it
//!   was unreachable during the day. A paused deployment posted all day and
//!   refused only at night.
//! * **The manual surfaces exempted themselves.** `post` / `xpst_post` never
//!   asked the live guard at all, so a paused deployment still published through
//!   them, and so did a deployment with no `XPST_ALLOW_LIVE_PUBLISH`.
//!
//! The pause is therefore the guard's **first** question, ahead of the window,
//! ahead of the switch, and ahead of every other refusal: a paused deployment
//! refuses with [`POSTING_PAUSED`] whatever the hour, whatever the surface, and
//! whatever `XPST_ALLOW_LIVE_PUBLISH` says. `XPST_ALLOW_LIVE_PUBLISH=1` is still
//! required for any live action (Gate L) — it is a second, independent lock, not
//! an override of the first.
//!
//! The pause is asked through [`crate::window::posting_pause_reason`], the same
//! function the deferral and the dry run use, so the three cannot disagree about
//! whether this deployment is paused.

use xpst_core::preflight::PreflightHost;

use crate::window::{posting_pause_reason, posting_pause_reason_with, POSTING_PAUSED_ENV};

/// The switch that allows a live publish.
pub const ALLOW_LIVE_PUBLISH_ENV: &str = "XPST_ALLOW_LIVE_PUBLISH";

/// The error code a refusal carries when the switch is missing.
pub const LIVE_PUBLISH_DISABLED: &str = "LIVE_PUBLISH_DISABLED";

/// The error code a refusal carries when the deployment is paused.
pub const POSTING_PAUSED: &str = "POSTING_PAUSED";

/// Env spellings that turn the switch on, the shipped `_TRUE_SPELLINGS` set.
const TRUE_SPELLINGS: [&str; 4] = ["1", "true", "yes", "on"];

/// What the guard decided for one invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveGuard {
    /// The caller asked for a dry run: plan, never publish.
    DryRun,
    /// The caller set the switch and the deployment is not paused: the live path
    /// may run.
    Allowed,
    /// The deployment is paused: nothing may publish, whatever the hour and
    /// whatever the switch says.
    Paused {
        /// Why the deployment is paused (`XPST_POSTING_PAUSED is set`, …).
        reason: String,
        /// The sentence the surface prints.
        message: String,
    },
    /// Nothing allowed it: the command must not publish.
    Refused {
        /// The sentence the surface prints.
        message: String,
    },
}

impl LiveGuard {
    /// Whether the live path may run.
    #[must_use]
    pub fn allows_publish(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    /// Whether the deployment is paused.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        matches!(self, Self::Paused { .. })
    }

    /// The refusal sentence, when this is a refusal.
    #[must_use]
    pub fn refusal(&self) -> Option<&str> {
        match self {
            Self::Paused { message, .. } | Self::Refused { message } => Some(message),
            _ => None,
        }
    }

    /// The stable error code a refusal carries.
    #[must_use]
    pub fn refusal_code(&self) -> Option<&'static str> {
        match self {
            Self::Paused { .. } => Some(POSTING_PAUSED),
            Self::Refused { .. } => Some(LIVE_PUBLISH_DISABLED),
            _ => None,
        }
    }

    /// The payload a surface serves for a refusal.
    #[must_use]
    pub fn refusal_payload(&self) -> Option<serde_json::Value> {
        let message = self.refusal()?;
        let code = self.refusal_code()?;
        Some(serde_json::json!({
            "ok": false,
            "status": "refused",
            "error": {
                "code": code,
                "message": message,
            },
            "blockers": [message],
            "exit_code": 1,
        }))
    }
}

/// Decide whether this invocation may publish live, for a caller that has no
/// config view (the decision table's own tests, and a surface that only knows
/// the environment).
///
/// The deployment is treated as unpaused; a surface that HAS a config view calls
/// [`live_guard_for`] so the config's own pause is honoured.
#[must_use]
pub fn live_guard(env: &dyn Fn(&str) -> Option<String>, dry_run: bool) -> LiveGuard {
    live_guard_with(env, dry_run, false, POSTING_PAUSED_ENV)
}

/// Decide whether this invocation may publish live, honouring the profile's own
/// `schedule.posting_paused`.
///
/// This is the call every live surface makes: the pause is a fact about the
/// deployment, so it has to come from the config the surface already resolved.
#[must_use]
pub fn live_guard_for(
    env: &dyn Fn(&str) -> Option<String>,
    dry_run: bool,
    host: &dyn PreflightHost,
) -> LiveGuard {
    live_guard_with(env, dry_run, host.posting_paused(), POSTING_PAUSED_ENV)
}

/// The decision, with the pause's two inputs named by the caller.
///
/// `pause_env` exists so a test can prove the pause without mutating the process
/// environment, which every test in a binary shares; production passes
/// [`POSTING_PAUSED_ENV`].
///
/// The order is the contract:
///
/// 1. **the dry run** — it plans and never publishes, so it needs no switch and
///    a paused deployment may still be inspected (refusing a dry run would take
///    away the one safe way to check a paused profile);
/// 2. **the pause** — a paused deployment publishes nothing, so it wins over the
///    switch and over the posting window alike;
/// 3. **the switch** — its absence is a refusal, not a warning, because a
///    warning is what the previous tree had and it posted.
#[must_use]
pub fn live_guard_with(
    env: &dyn Fn(&str) -> Option<String>,
    dry_run: bool,
    posting_paused_in_config: bool,
    pause_env: &str,
) -> LiveGuard {
    if dry_run {
        return LiveGuard::DryRun;
    }
    let pause_reason = posting_pause_reason_with(env, posting_paused_in_config, pause_env);
    if !pause_reason.is_empty() {
        return LiveGuard::Paused {
            message: format!(
                "posting is paused ({pause_reason}): nothing was fetched and nothing was \
                 published. Clear the pause (`xpst schedule resume`, or unset {pause_env}) to \
                 publish again — {ALLOW_LIVE_PUBLISH_ENV}=1 does not override it."
            ),
            reason: pause_reason,
        };
    }
    let enabled = env(ALLOW_LIVE_PUBLISH_ENV)
        .map(|raw| raw.trim().to_ascii_lowercase())
        .is_some_and(|raw| TRUE_SPELLINGS.contains(&raw.as_str()));
    if enabled {
        return LiveGuard::Allowed;
    }
    LiveGuard::Refused {
        message: format!(
            "live publishing is disabled for this command: nothing was fetched and nothing was \
             published. Set {ALLOW_LIVE_PUBLISH_ENV}=1 to publish for real, or pass --dry-run to \
             plan without publishing."
        ),
    }
}

/// The pause reason for a profile, for a surface that wants to say why.
///
/// A thin re-export so a caller does not have to reach into [`crate::window`] for
/// the one function the guard and the deferral share.
#[must_use]
pub fn pause_reason(
    env: &dyn Fn(&str) -> Option<String>,
    posting_paused_in_config: bool,
) -> String {
    posting_pause_reason(env, posting_paused_in_config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(name: &'static str, value: &'static str) -> impl Fn(&str) -> Option<String> {
        move |asked: &str| (asked == name).then(|| value.to_owned())
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    /// A host that answers only the pause question.
    struct PausedHost(bool);

    impl PreflightHost for PausedHost {
        fn enabled(&self, _: &str) -> bool {
            true
        }
        fn auth(&self, _: &str) -> xpst_core::preflight::AuthReadiness {
            xpst_core::preflight::AuthReadiness::unchecked()
        }
        fn quota(&self, _: &str) -> xpst_core::preflight::QuotaReadiness {
            xpst_core::preflight::QuotaReadiness::unchecked()
        }
        fn verify_media(&self, _: &str, _: &str, _: bool) -> xpst_core::preflight::MediaVerdict {
            xpst_core::preflight::MediaVerdict::default()
        }
        fn transform(&self, platform: &str, _: &str) -> xpst_core::preflight::TransformPlan {
            xpst_core::preflight::TransformPlan::transcode(platform, "test host")
        }
        fn risk_advisory(&self, _: &str) -> Option<xpst_core::preflight::PreflightIssue> {
            None
        }
        fn tiktok_route(&self) -> Option<xpst_core::visibility::TiktokRoute> {
            None
        }
        fn posting_paused(&self) -> bool {
            self.0
        }
    }

    #[test]
    fn a_dry_run_needs_no_switch() {
        assert_eq!(live_guard(&no_env, true), LiveGuard::DryRun);
        assert!(!live_guard(&no_env, true).allows_publish());
    }

    #[test]
    fn a_bare_live_run_is_refused_and_names_the_switch() {
        let guard = live_guard(&no_env, false);
        assert!(!guard.allows_publish());
        let message = guard.refusal().expect("a refusal");
        assert!(message.contains(ALLOW_LIVE_PUBLISH_ENV), "{message}");
        assert!(message.contains("--dry-run"), "{message}");
        let payload = guard.refusal_payload().expect("a payload");
        assert_eq!(payload["error"]["code"], LIVE_PUBLISH_DISABLED);
        assert_eq!(payload["exit_code"], 1);
    }

    #[test]
    fn every_shipped_true_spelling_allows_the_live_path() {
        for spelling in ["1", "true", "TRUE", " yes ", "on"] {
            let env =
                move |asked: &str| (asked == ALLOW_LIVE_PUBLISH_ENV).then(|| spelling.to_owned());
            assert!(
                live_guard(&env, false).allows_publish(),
                "`{spelling}` should allow a live publish"
            );
        }
    }

    #[test]
    fn a_false_spelling_still_refuses() {
        for spelling in ["0", "false", "no", "off", ""] {
            let env =
                move |asked: &str| (asked == ALLOW_LIVE_PUBLISH_ENV).then(|| spelling.to_owned());
            assert!(
                !live_guard(&env, false).allows_publish(),
                "`{spelling}` must not allow a live publish"
            );
        }
    }

    #[test]
    fn another_variable_does_not_allow_it() {
        let env = env_with("XPST_SOMETHING_ELSE", "1");
        assert!(!live_guard(&env, false).allows_publish());
    }

    // ── The pause is absolute ──────────────────────────────────────────────

    #[test]
    fn a_paused_deployment_refuses_even_with_the_switch_set() {
        let env = |asked: &str| match asked {
            ALLOW_LIVE_PUBLISH_ENV => Some("1".to_owned()),
            POSTING_PAUSED_ENV => Some("1".to_owned()),
            _ => None,
        };
        let guard = live_guard(&env, false);
        assert!(guard.is_paused(), "{guard:?}");
        assert!(!guard.allows_publish());
        let message = guard.refusal().expect("a refusal");
        assert!(message.contains("posting is paused"), "{message}");
        assert!(
            message.contains(ALLOW_LIVE_PUBLISH_ENV),
            "the refusal must say the switch does not override it: {message}"
        );
        let payload = guard.refusal_payload().expect("a payload");
        assert_eq!(payload["error"]["code"], POSTING_PAUSED);
        assert_eq!(payload["exit_code"], 1);
    }

    #[test]
    fn a_paused_deployment_refuses_a_live_run_too() {
        // A dry run is the one safe way to inspect a paused profile, so it is
        // allowed; the live path is not.
        let env = env_with(POSTING_PAUSED_ENV, "true");
        assert_eq!(live_guard(&env, true), LiveGuard::DryRun);
        let guard = live_guard(&env, false);
        assert!(guard.is_paused(), "{guard:?}");
        assert!(!guard.allows_publish());
    }

    #[test]
    fn the_config_pause_refuses_without_any_environment_variable() {
        let guard = live_guard_for(&no_env, false, &PausedHost(true));
        assert!(guard.is_paused(), "{guard:?}");
        let message = guard.refusal().expect("a refusal");
        assert!(
            message.contains("schedule.posting_paused is true in config"),
            "{message}"
        );
    }

    #[test]
    fn an_unpaused_deployment_with_the_switch_still_publishes() {
        let env = env_with(ALLOW_LIVE_PUBLISH_ENV, "1");
        assert_eq!(
            live_guard_for(&env, false, &PausedHost(false)),
            LiveGuard::Allowed
        );
    }

    #[test]
    fn the_pause_beats_the_window_because_it_is_asked_first() {
        // The guard takes no clock at all: there is no ordering left to get
        // wrong. This test exists to pin that — a future edit that reintroduces
        // a window parameter here has to delete this comment.
        let env = env_with(POSTING_PAUSED_ENV, "1");
        assert!(live_guard(&env, false).is_paused());
        assert!(live_guard_for(&env, false, &PausedHost(false)).is_paused());
    }
}
