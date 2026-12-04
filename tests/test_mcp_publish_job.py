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
from typing import TYPE_CHECKING

import pytest

from xpst.config import XPSTConfig
from xpst.mcp import server as mcp_server
from xpst.mcp.server import TOOLS, _handle_publish_job, result_is_error

if TYPE_CHECKING:
    from pathlib import Path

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
