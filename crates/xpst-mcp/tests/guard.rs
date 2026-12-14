//! Consent tiering: mutating tools are refused unless explicitly allowed, and
//! the refusal text is the Python text.

use serde_json::json;
use xpst_mcp::guard::ConsentPolicy;
use xpst_mcp::registry::registry;

fn entry(name: &str) -> &'static xpst_mcp::ToolEntry {
    registry()
        .get(name)
        .unwrap_or_else(|| panic!("{name} missing"))
}

#[test]
fn read_only_tools_need_no_consent() {
    let policy = ConsentPolicy::default();
    for tool in [
        "xpst_status",
        "xpst_config_show",
        "xpst_schedule_list",
        "xpst_rate_limit_status",
        "xpst_providers",
    ] {
        assert!(
            policy.permits(entry(tool), &json!({})).is_ok(),
            "{tool} must be free to call"
        );
        assert!(policy.confirms(entry(tool), &json!({})).is_ok());
    }
}

#[test]
fn mutating_tools_are_refused_by_default() {
    let policy = ConsentPolicy::default();
    let err = policy
        .permits(entry("xpst_post"), &json!({}))
        .expect_err("default denies");
    assert_eq!(err.code(), "consent_denied");
    let message = err.to_string();
    assert!(
        message.contains("xpst_post posts to or mutates REAL accounts."),
        "{message}"
    );
    assert!(message.contains("XPST_MCP_ALLOW_MUTATIONS=1"), "{message}");
    assert!(message.contains("XPST_MCP_REQUIRE_CONFIRM=1"), "{message}");
}

#[test]
fn read_only_mode_blocks_even_an_allowed_mutation() {
    let policy = ConsentPolicy {
        read_only: true,
        allow_mutations: true,
        require_confirm: false,
    };
    let err = policy
        .permits(entry("xpst_run"), &json!({}))
        .expect_err("read-only denies");
    assert_eq!(
        err.to_string(),
        "Blocked: xpst_run is disabled (XPST_MCP_READONLY is set). \
         Unset it to allow posting/mutating tools."
    );
}

#[test]
fn allowed_mutations_pass_without_confirmation() {
    let policy = ConsentPolicy {
        read_only: false,
        allow_mutations: true,
        require_confirm: false,
    };
    assert!(policy.permits(entry("xpst_delete"), &json!({})).is_ok());
    assert!(policy.confirms(entry("xpst_delete"), &json!({})).is_ok());
}

#[test]
fn confirmation_mode_requires_confirm_true_per_call() {
    let policy = ConsentPolicy {
        read_only: false,
        allow_mutations: false,
        require_confirm: true,
    };
    assert!(policy.permits(entry("xpst_disconnect"), &json!({})).is_ok());

    let err = policy
        .confirms(entry("xpst_disconnect"), &json!({}))
        .expect_err("missing confirm");
    assert!(err
        .to_string()
        .contains("Re-call with \"confirm\": true to proceed."));

    assert!(policy
        .confirms(entry("xpst_disconnect"), &json!({"confirm": true}))
        .is_ok());
    // A non-boolean truthy value is not confirmation, matching Python's
    // `arguments.get("confirm")` on a real bool field.
    assert!(policy
        .confirms(entry("xpst_disconnect"), &json!({"confirm": "true"}))
        .is_err());
}

/// Pausing writes a file, so it is gated; resuming writes and re-enables
/// publishing, so it is gated too.
///
/// The shipped Python registry deliberately leaves `xpst_schedule_pause` out of
/// `_MUTATING_TOOLS` ("stopping posts is always safe"). That reasoning is about
/// the POSTING effect and is wrong about the WRITE: under `XPST_MCP_READONLY=1`
/// an agent could still create `schedule.paused.json`, and the only way back
/// (`xpst_schedule_resume`) is gated. Read-only mode means "cannot write", so
/// both are gated here.
#[test]
fn pausing_and_resuming_are_both_gated_because_both_write() {
    assert!(!entry("xpst_schedule_pause").is_read_only());
    assert!(!entry("xpst_schedule_resume").is_read_only());
    // The setup tools that write are gated; the one that only reads is not.
    assert!(!entry("xpst_setup_start").is_read_only());
    assert!(!entry("xpst_setup_resume").is_read_only());
    assert!(!entry("xpst_setup_reset").is_read_only());
    assert!(entry("xpst_setup_status").is_read_only());
}

// ── The per-action consent tier (`xpst_publish_job`) ────────────────────────
//
// One tool, four actions, and the tier is a property of the CALL: `status` and
// `list` read the local job ledger, `create` and `cancel` change what will go
// out. These pin the split in both directions plus the fail-closed default for
// an action the guard cannot classify — the same four cases the Python suite
// pins in `tests/test_mcp_publish_job.py`.

#[test]
fn publish_job_read_actions_are_free_with_no_opt_in() {
    let policy = ConsentPolicy::default();
    for action in ["list", "status"] {
        let arguments = json!({ "action": action, "job_id": "any-id" });
        assert!(
            policy
                .permits(entry("xpst_publish_job"), &arguments)
                .is_ok(),
            "action={action} must be readable without opting into mutations"
        );
        assert!(policy
            .confirms(entry("xpst_publish_job"), &arguments)
            .is_ok());
    }
}

#[test]
fn publish_job_read_actions_are_free_under_read_only_too() {
    let policy = ConsentPolicy {
        read_only: true,
        allow_mutations: false,
        require_confirm: false,
    };
    for action in ["list", "status"] {
        let arguments = json!({ "action": action });
        assert!(
            policy
                .permits(entry("xpst_publish_job"), &arguments)
                .is_ok(),
            "XPST_MCP_READONLY means no mutations, not no reads (action={action})"
        );
    }
}

#[test]
fn publish_job_mutating_actions_are_refused_by_default() {
    let policy = ConsentPolicy::default();
    for action in ["create", "cancel"] {
        let arguments = json!({ "action": action, "job_id": "any-id" });
        let err = policy
            .permits(entry("xpst_publish_job"), &arguments)
            .expect_err("default denies a mutation");
        assert_eq!(err.code(), "consent_denied");
        assert!(
            err.to_string().contains("XPST_MCP_ALLOW_MUTATIONS=1"),
            "{err}"
        );
    }
}

#[test]
fn publish_job_mutating_actions_are_refused_under_read_only() {
    let policy = ConsentPolicy {
        read_only: true,
        allow_mutations: true,
        require_confirm: false,
    };
    for action in ["create", "cancel"] {
        let arguments = json!({ "action": action });
        let err = policy
            .permits(entry("xpst_publish_job"), &arguments)
            .expect_err("read-only denies a mutation");
        assert!(err.to_string().contains("XPST_MCP_READONLY"), "{err}");
    }
}

#[test]
fn publish_job_unclassifiable_action_is_gated_fail_closed() {
    let policy = ConsentPolicy::default();
    for arguments in [
        json!({}),
        json!({ "action": "explode" }),
        json!({ "action": "" }),
        json!({ "action": null }),
        json!({ "action": 7 }),
        json!({ "action": "LIST" }),
        json!({ "action": " list " }),
    ] {
        let err = policy
            .permits(entry("xpst_publish_job"), &arguments)
            .expect_err("an unclassifiable action must not become a read bypass");
        assert_eq!(err.code(), "consent_denied", "{arguments}");
        assert!(
            err.to_string().contains("XPST_MCP_ALLOW_MUTATIONS=1"),
            "{arguments}: {err}"
        );
    }
}
