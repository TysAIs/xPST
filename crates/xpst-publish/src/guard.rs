//! The live-publish guard: a batch command must not reach a real account by
//! accident.
//!
//! `run`, `watch`, `schedule run`, `backfill` and `failures retry` (and the MCP
//! `xpst_run` / `xpst_backfill` / `xpst_failures_retry`) publish to whatever
//! profile they resolve. A bare `xpst run` therefore posts to the operator's
//! real accounts — which is exactly what happened during tranche 7's review: a
//! reviewer ran the binary to see the source half work and a video went live on
//! the real YouTube channel. The card's state-safety clause ("nothing posts to a
//! real account") was unenforced by the tree, and a reviewer doing what the
//! card's own DONE-WHEN list asks had no way to know.
//!
//! So the batch surfaces are **off by default** and a live publish needs an
//! explicit, per-process switch:
//!
//! * `--dry-run` is always allowed — it plans and never publishes;
//! * `XPST_ALLOW_LIVE_PUBLISH=1` (the shipped `_TRUE_SPELLINGS` set) allows the
//!   live path;
//! * anything else refuses, before the source is fetched and before a plan is
//!   journalled, with a sentence that names the switch.
//!
//! **Why an environment variable and not a config key.** The pause is a
//! property of *this invocation* — a test, a CI row, a reviewer's probe — not of
//! the profile. A config key would have to be written into `~/.xpst/config.yaml`
//! (which the card forbids touching) and would then be inherited by every later
//! run. An env var is per-process, cannot leak into a profile, and is the same
//! shape the shipped engine already uses for `XPST_POSTING_PAUSED`.
//!
//! **What is deliberately NOT guarded.** `post` / `xpst_post` are the manual
//! surfaces: a human typing `xpst post --video x.mp4` has already said "publish
//! this now", and the shipped engine's own deferral/pause rules apply there.
//! The guard covers the commands that publish *on their own* — the ones a cron
//! job or an agent can fire without a human in the loop.

/// The switch that allows a live publish.
pub const ALLOW_LIVE_PUBLISH_ENV: &str = "XPST_ALLOW_LIVE_PUBLISH";

/// The error code a refusal carries.
pub const LIVE_PUBLISH_DISABLED: &str = "LIVE_PUBLISH_DISABLED";

/// Env spellings that turn the switch on, the shipped `_TRUE_SPELLINGS` set.
const TRUE_SPELLINGS: [&str; 4] = ["1", "true", "yes", "on"];

/// What the guard decided for one invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveGuard {
    /// The caller asked for a dry run: plan, never publish.
    DryRun,
    /// The caller set the switch: the live path may run.
    Allowed,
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

    /// The refusal sentence, when this is a refusal.
    #[must_use]
    pub fn refusal(&self) -> Option<&str> {
        match self {
            Self::Refused { message } => Some(message),
            _ => None,
        }
    }

    /// The payload a surface serves for a refusal.
    #[must_use]
    pub fn refusal_payload(&self) -> Option<serde_json::Value> {
        let message = self.refusal()?;
        Some(serde_json::json!({
            "ok": false,
            "status": "refused",
            "error": {
                "code": LIVE_PUBLISH_DISABLED,
                "message": message,
            },
            "blockers": [message],
            "exit_code": 1,
        }))
    }
}

/// Decide whether this invocation may publish live.
///
/// `dry_run` wins over everything: a dry run never publishes, so it needs no
/// switch. Otherwise the switch decides, and its absence is a refusal — not a
/// warning, because a warning is what the previous tree had and it posted.
#[must_use]
pub fn live_guard(env: &dyn Fn(&str) -> Option<String>, dry_run: bool) -> LiveGuard {
    if dry_run {
        return LiveGuard::DryRun;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(name: &'static str, value: &'static str) -> impl Fn(&str) -> Option<String> {
        move |asked: &str| (asked == name).then(|| value.to_owned())
    }

    fn no_env(_: &str) -> Option<String> {
        None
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
        let env = env_with("XPST_POSTING_PAUSED", "1");
        assert!(!live_guard(&env, false).allows_publish());
    }
}
