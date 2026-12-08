"""`xpst_publish_job` over the real MCP surface: registration and a round trip.

The job model's own behaviour is covered by ``tests/test_publish_jobs.py``. This
file proves the *boundary an agent hits*: the tool is registered with a schema
that forbids unknown arguments, a create returns a job id, and a status call for
that id returns the same job — through the same dispatch path the server uses,
with the consent guard in front of it.

Nothing here publishes, uploads or opens a socket: every call is a local document
read or write under a scratch profile.
"""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

import pytest

from xpst.config import XPSTConfig
from xpst.mcp import server as mcp_server
from xpst.mcp.server import TOOLS, _handle_publish_job, result_is_error

pytest.importorskip("mcp")


def _tool(name: str):
    return next(tool for tool in TOOLS if tool.name == name)


def _schema(tool) -> dict:
    # The SDK line decides the attribute name: 1.x uses `inputSchema`, 2.x
    # `input_schema`. Both are read so the test is neutral across the pin.
    return getattr(tool, "inputSchema", None) or tool.input_schema


def _text(result) -> str:
    return result.content[0].text


@pytest.fixture()
def config(tmp_path: Path) -> XPSTConfig:
    cfg = XPSTConfig()
    cfg.config_dir = str(tmp_path)
    return cfg


def test_the_tool_is_registered_with_the_four_actions() -> None:
    schema = _schema(_tool("xpst_publish_job"))
    assert schema["properties"]["action"]["enum"] == ["create", "status", "list", "cancel"]
    assert schema["required"] == ["action"]
    assert schema["additionalProperties"] is False


def test_the_tool_is_a_mutating_tool_so_the_consent_guard_covers_it() -> None:
    assert "xpst_publish_job" in mcp_server._MUTATING_TOOLS


def test_a_create_then_status_round_trip(config: XPSTConfig) -> None:
    created = asyncio.run(
        _handle_publish_job(
            config,
            {
                "action": "create",
                "content": {"content_type": "text", "caption": "hello from a fixture"},
                "targets": ["x"],
            },
        )
    )
    assert not result_is_error(created)
    payload = json.loads(_text(created))
    job_id = payload["job"]["id"]
    assert payload["job"]["state"] == "queued"

    read = asyncio.run(_handle_publish_job(config, {"action": "status", "job_id": job_id}))
    assert not result_is_error(read)
    again = json.loads(_text(read))
    assert again["job"]["id"] == job_id
    assert again["job"]["content"]["caption"] == "hello from a fixture"


def test_a_create_that_publishes_nowhere_is_an_error_with_the_refusals(
    config: XPSTConfig,
) -> None:
    result = asyncio.run(
        _handle_publish_job(
            config,
            {
                "action": "create",
                "content": {"content_type": "text", "caption": "hello"},
                "targets": ["youtube"],
            },
        )
    )
    assert result_is_error(result)
    payload = json.loads(_text(result))
    assert payload["ok"] is False
    assert payload["error"] == "JOB_REQUEST_INVALID"
    assert any(row["code"] == "content_type.unsupported" for row in payload["refusals"])


def test_list_returns_the_queue(config: XPSTConfig) -> None:
    asyncio.run(
        _handle_publish_job(
            config,
            {
                "action": "create",
                "content": {"content_type": "text", "caption": "hello"},
                "targets": ["x"],
            },
        )
    )
    result = asyncio.run(_handle_publish_job(config, {"action": "list"}))
    payload = json.loads(_text(result))
    assert payload["count"] == 1
    assert payload["jobs"][0]["job"]["state"] == "queued"


def test_an_unknown_job_id_is_an_error_not_an_empty_success(config: XPSTConfig) -> None:
    result = asyncio.run(_handle_publish_job(config, {"action": "status", "job_id": "nope"}))
    assert result_is_error(result)
    assert json.loads(_text(result))["error"] == "JOB_UNKNOWN"


def test_the_consent_guard_refuses_a_create_without_opt_in(
    config: XPSTConfig, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The guard, not the handler, is what stops an unwatched agent queueing a post."""
    for variable in ("XPST_MCP_READONLY", "XPST_MCP_REQUIRE_CONFIRM", "XPST_MCP_ALLOW_MUTATIONS"):
        monkeypatch.delenv(variable, raising=False)
    blocked = mcp_server._guardrail_block(
        "xpst_publish_job",
        {"action": "create", "content": {"content_type": "text", "caption": "hi"}, "targets": ["x"]},
    )
    assert blocked is not None
    assert result_is_error(blocked)
    assert "xpst_publish_job" in _text(blocked)


# ── The per-action consent tier ──────────────────────────────────────────────
#
# `xpst_publish_job` is one tool with four actions, and the tier is a property
# of the CALL: `status`/`list` read the local job ledger, `create`/`cancel`
# change what will go out. These tests pin the split in both directions, plus
# the fail-closed default for an action the guard cannot classify. The comment
# above the registry entry states this contract; without these tests it was
# prose that the code contradicted.

_CONSENT_VARIABLES = ("XPST_MCP_READONLY", "XPST_MCP_REQUIRE_CONFIRM", "XPST_MCP_ALLOW_MUTATIONS")


def _clear_consent_env(monkeypatch: pytest.MonkeyPatch) -> None:
    for variable in _CONSENT_VARIABLES:
        monkeypatch.delenv(variable, raising=False)


@pytest.mark.parametrize("action", ["list", "status"])
def test_the_read_actions_are_not_gated_with_no_env_set(
    action: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Reading the queue is safe, so the default (no opt-in) must allow it."""
    _clear_consent_env(monkeypatch)
    arguments: dict = {"action": action}
    if action == "status":
        arguments["job_id"] = "any-id"
    assert mcp_server._guardrail_block("xpst_publish_job", arguments) is None


@pytest.mark.parametrize("action", ["list", "status"])
def test_the_read_actions_are_not_gated_under_readonly_either(
    action: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    """XPST_MCP_READONLY means "no mutations", not "no reads"."""
    _clear_consent_env(monkeypatch)
    monkeypatch.setenv("XPST_MCP_READONLY", "1")
    arguments: dict = {"action": action}
    if action == "status":
        arguments["job_id"] = "any-id"
    assert mcp_server._guardrail_block("xpst_publish_job", arguments) is None


@pytest.mark.parametrize("action", ["create", "cancel"])
def test_the_mutating_actions_are_gated_with_no_env_set(
    action: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    _clear_consent_env(monkeypatch)
    blocked = mcp_server._guardrail_block(
        "xpst_publish_job",
        {"action": action, "job_id": "any-id", "content": {"content_type": "text"}, "targets": ["x"]},
    )
    assert blocked is not None
    assert result_is_error(blocked)
    assert "XPST_MCP_ALLOW_MUTATIONS" in _text(blocked)


@pytest.mark.parametrize("action", ["create", "cancel"])
def test_the_mutating_actions_are_gated_under_readonly(
    action: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    _clear_consent_env(monkeypatch)
    monkeypatch.setenv("XPST_MCP_READONLY", "1")
    blocked = mcp_server._guardrail_block(
        "xpst_publish_job", {"action": action, "job_id": "any-id"}
    )
    assert blocked is not None
    assert "XPST_MCP_READONLY" in _text(blocked)


@pytest.mark.parametrize(
    "arguments",
    [
        pytest.param({}, id="absent"),
        pytest.param({"action": "explode"}, id="unknown"),
        pytest.param({"action": ""}, id="empty"),
        pytest.param({"action": None}, id="null"),
        pytest.param({"action": 7}, id="not-a-string"),
        pytest.param({"action": "LIST"}, id="wrong-case"),
        pytest.param({"action": " list "}, id="padded"),
    ],
)
def test_an_unclassifiable_action_is_gated_fail_closed(
    arguments: dict, monkeypatch: pytest.MonkeyPatch
) -> None:
    """An action the guard cannot classify must not become a read bypass.

    The handler defaults an absent action to `status`, but the guard must not
    infer a read from a missing field — the schema requires `action`, so a call
    without one is malformed and gets the mutation refusal, not a free read.
    """
    _clear_consent_env(monkeypatch)
    blocked = mcp_server._guardrail_block("xpst_publish_job", arguments)
    assert blocked is not None, f"{arguments!r} slipped past the guard"
    assert result_is_error(blocked)
    assert "XPST_MCP_ALLOW_MUTATIONS" in _text(blocked)


def test_the_read_actions_reach_the_handler_through_the_real_dispatch(
    config: XPSTConfig, monkeypatch: pytest.MonkeyPatch
) -> None:
    """End to end: no env set, `list` and `status` answer instead of being refused.

    This is the defect the card measured — the guard sat in front of the
    handler, so an agent could not read the queue at all without opting into
    mutations. The guard unit tests above pin the decision; this one pins that
    the decision is what the server actually applies.
    """
    _clear_consent_env(monkeypatch)
    monkeypatch.setenv("XPST_CONFIG_DIR", str(config.config_dir))
    monkeypatch.setattr(mcp_server, "_server", mcp_server.XPSTMCPServer(config))
    # The dispatch path writes an audit line per call; pin it inside the scratch
    # profile so this test cannot append to a live ~/.xpst/logs/mcp_audit.jsonl.
    from xpst.utils import audit_logger

    audit_path = Path(config.config_dir) / "logs" / "mcp_audit.jsonl"
    audit_path.parent.mkdir(parents=True, exist_ok=True)
    monkeypatch.setattr(audit_logger, "_AUDIT_LOG_PATH", audit_path)

    created = asyncio.run(
        _handle_publish_job(
            config,
            {
                "action": "create",
                "content": {"content_type": "text", "caption": "read me"},
                "targets": ["x"],
            },
        )
    )
    job_id = json.loads(_text(created))["job"]["id"]

    listed = asyncio.run(mcp_server.handle_call_tool("xpst_publish_job", {"action": "list"}))
    assert not result_is_error(listed), _text(listed)
    assert json.loads(_text(listed))["count"] == 1

    read = asyncio.run(
        mcp_server.handle_call_tool("xpst_publish_job", {"action": "status", "job_id": job_id})
    )
    assert not result_is_error(read), _text(read)
    assert json.loads(_text(read))["job"]["id"] == job_id

    # And the mutating half is still refused by the same dispatch path.
    refused = asyncio.run(
        mcp_server.handle_call_tool(
            "xpst_publish_job",
            {
                "action": "create",
                "content": {"content_type": "text", "caption": "nope"},
                "targets": ["x"],
            },
        )
    )
    assert result_is_error(refused)
    assert "XPST_MCP_ALLOW_MUTATIONS" in _text(refused)
