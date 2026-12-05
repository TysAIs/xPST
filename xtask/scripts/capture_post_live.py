"""Capture the live `post` path's payloads from the shipped Python engine.

The dry run's fixture (`capture_local_surface.py`) proves the *plan*. This script
proves the *publish*: it drives the real `xpst post` command (and the real
`xpst_post` MCP handler) in-process against an `httpx.MockTransport` that
emulates the five AT Protocol endpoints the Bluesky adapter calls, and records
the JSON document the surface serves plus the state it leaves behind.

Why in-process rather than a subprocess: the transport has to be injected into the
`BlueskyUploader` the engine builds, and a subprocess cannot be monkeypatched from
outside. `CliRunner` runs the real Click command with the real engine, and the MCP
row calls `_handle_post` with a real `XPSTMCPServer`; only the socket is replaced.

What is recorded per scenario:

* ``surface`` — ``cli`` or ``mcp``;
* ``stdout`` — the parsed document, exactly as the surface served it;
* ``exit_code`` (CLI) / ``is_error`` (MCP);
* ``state`` — `state.json` after the run, with the clock fields masked;
* ``schedule`` — `schedule.json` after the run (a deferral writes one);
* ``cooldowns`` — `rate_cooldowns.json` after the run (a 429 writes one);
* ``rate_limits`` — whether the Rust-schema ledger exists (Python never writes it);
* ``journal`` — the plan ids under `plans/` (Python writes none);
* ``pds`` — what the fake PDS was asked to do (calls, records, deletes).

Nothing here touches the network or the operator's `~/.xpst`: every path is a
scratch profile under the harness's temp dir.

Run:

    PYTHONPATH=src XPST_PYTHON=<venv>/bin/python <venv>/bin/python \
        xtask/scripts/capture_post_live.py --write
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any

# The identity is fictional on purpose: the public-safety scan fails a real
# handle anywhere in the tree.
IDENTIFIER = "xpst-fake.example"
APP_PASSWORD = "app-password-for-tests"
DID = "did:plc:xpstfakeaccount"
SERVICE = "https://pds.example"

#: 2026-12-04T16:00:00Z — 09:00 in America/Denver, INSIDE the 8–23 window.
INSIDE_WINDOW_MS = 1_796_400_000_000
#: 2026-12-04T10:00:00Z — 03:00 in America/Denver, OUTSIDE the window.
OUTSIDE_WINDOW_MS = 1_796_378_400_000

#: `monitoring.log_level: CRITICAL` silences the console handler (which writes to
#: stderr, and on a runner with a TTY is interleaved into the captured stdout);
#: `log_file` stays inside the scratch profile so nothing reaches `~/.xpst`.
CONFIG = """\
version: 4
monitoring:
  log_level: CRITICAL
  log_file: PROFILE/logs/xpst.log
accounts:
  youtube:
    enabled: false
  x:
    enabled: false
  instagram:
    enabled: false
  tiktok:
    enabled: false
  bluesky:
    enabled: BLUESKY_ENABLED
    identifier: IDENTIFIER
    service: SERVICE
"""


def config_for(profile: str, bluesky_enabled: bool) -> str:
    """The profile's `config.yaml`, with the two knobs a scenario varies."""
    return (
        CONFIG.replace("PROFILE", profile)
        .replace("IDENTIFIER", IDENTIFIER)
        .replace("SERVICE", SERVICE)
        .replace("BLUESKY_ENABLED", "true" if bluesky_enabled else "false")
    )


class FakePds:
    """The five AT Protocol endpoints the adapter calls, in memory."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, str]] = []
        self.records: list[dict[str, Any]] = []
        self.deleted: list[str] = []
        self.rate_limited = False
        self.lose_create_response = False

    def handler(self, request: Any) -> Any:
        import httpx

        path = request.url.path.rsplit("/xrpc/", 1)[-1]
        self.calls.append((request.method, path))
        body: dict[str, Any] = {}
        if request.content and request.headers.get("content-type") == "application/json":
            body = json.loads(request.content)

        if path == "com.atproto.server.createSession":
            return httpx.Response(
                200,
                json={
                    "did": DID,
                    "handle": IDENTIFIER,
                    "accessJwt": "access-token-1",
                    "refreshJwt": "refresh-token-1",
                    "active": True,
                },
            )
        if path == "com.atproto.repo.createRecord":
            if self.rate_limited:
                return httpx.Response(
                    429,
                    headers={"retry-after": "900"},
                    json={"error": "RateLimitExceeded", "message": "Too many requests"},
                )
            self.records.append(body)
            rkey = f"3krecord{len(self.records)}"
            if self.lose_create_response:
                # The record is committed; the client never hears about it.
                raise httpx.ReadError("connection reset after the request was written")
            return httpx.Response(
                200,
                json={"uri": f"at://{DID}/app.bsky.feed.post/{rkey}", "cid": "bafyrecord"},
            )
        if path == "com.atproto.repo.getRecord":
            rkey = request.url.params.get("rkey", "")
            uri = f"at://{DID}/app.bsky.feed.post/{rkey}"
            if uri in self.deleted or not any(
                record.get("rkey") == rkey for record in self.records
            ):
                return httpx.Response(
                    400, json={"error": "RecordNotFound", "message": "Could not locate record"}
                )
            return httpx.Response(
                200,
                json={"uri": uri, "value": {"$type": "app.bsky.feed.post"}},
            )
        if path == "com.atproto.repo.deleteRecord":
            self.deleted.append(
                f"at://{body.get('repo')}/app.bsky.feed.post/{body.get('rkey')}"
            )
            return httpx.Response(200, json={})
        return httpx.Response(404, json={"error": "MethodNotImplemented", "message": path})


def seed_profile(root: Path, scenario: dict[str, Any]) -> Path:
    """A fresh scratch profile for one scenario.

    One profile per scenario: a shared one would carry the previous scenario's
    `state.json` and `schedule.json` into the next, which is how a "paused queues
    nothing" row silently recorded a queue.
    """
    profile = root / scenario["name"]
    if profile.exists():
        shutil.rmtree(profile)
    (profile / "credentials").mkdir(parents=True, exist_ok=True)
    (profile / "config.yaml").write_text(
        config_for(str(profile), scenario.get("bluesky_enabled", True)),
        encoding="utf-8",
    )
    if scenario.get("credentials", True):
        from xpst.utils.credentials import CredentialStore

        store = CredentialStore(str(profile))
        store.store("bluesky_identifier", IDENTIFIER)
        store.store("bluesky_app_password", APP_PASSWORD)
    return profile


def mask_state(document: dict[str, Any]) -> dict[str, Any]:
    """Replace every clock stamp, so the fixture is machine-independent."""
    import re

    stamp = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}")

    def walk(value: Any) -> Any:
        if isinstance(value, dict):
            return {key: walk(item) for key, item in value.items()}
        if isinstance(value, list):
            return [walk(item) for item in value]
        if isinstance(value, str) and stamp.match(value):
            return "<STAMP>"
        return value

    return walk(document)


def mask_schedule(document: Any) -> Any:
    """Mask the entry id, the operation id and every clock stamp."""
    import re

    stamp = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}")
    entry_id = re.compile(r"schedule entry [0-9a-f]{8}")

    def walk(value: Any, key: str = "") -> Any:
        if isinstance(value, dict):
            return {name: walk(item, name) for name, item in value.items()}
        if isinstance(value, list):
            return [walk(item, key) for item in value]
        if key in {"id", "operation_id", "idempotency_key"} and isinstance(value, str):
            return "<ID>"
        if isinstance(value, str) and stamp.match(value):
            return "<STAMP>"
        if isinstance(value, str):
            # The deferral sentence names the entry id it just minted.
            return entry_id.sub("schedule entry <ID>", value)
        return value

    return walk(document)


def _seed_cooldown(profile: Path) -> None:
    """A cooldown already on disk: the gate must refuse and the PDS must not be
    asked to create anything.

    The window is anchored to the REAL clock, not the pinned one: the shipped
    `CooldownStore` measures `remaining_s` against `time.time()` (only the posting
    window honours `XPST_NOW_MS`), so a stamp derived from the pinned instant
    would already be in the past and the row would publish — proving nothing.
    """
    from datetime import datetime, timedelta

    now = datetime.now()
    (profile / "rate_cooldowns.json").write_text(
        json.dumps(
            {
                "bluesky": {
                    "strikes": 1,
                    "until_iso": (now + timedelta(hours=1)).isoformat(),
                    "last_hit_iso": now.isoformat(),
                    "last_reason": "earlier throttle",
                    "clean_publishes_since_hit": 0,
                }
            },
            indent=2,
        ),
        encoding="utf-8",
    )


def _seed_media(profile: Path, scenario: dict[str, Any]) -> None:
    """Write the media file a media scenario posts, inside the profile."""
    for name in scenario.get("media", []):
        target = profile / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(b"not really a video")


def _env_for(root: Path, profile: Path, scenario: dict[str, Any]) -> dict[str, str]:
    return {
        "XPST_CONFIG_DIR": str(profile),
        "XPST_NOW_MS": str(scenario["now_ms"]),
        "TZ": "America/Denver",
        "XPST_FFMPEG_PATH": str(root / "bin" / "ffmpeg"),
        "XPST_FFPROBE_PATH": str(root / "bin" / "ffprobe"),
        "XPST_YTDLP_PATH": str(root / "bin" / "yt-dlp"),
        "XPST_POSTING_PAUSED": scenario.get("posting_paused", ""),
        "COLUMNS": "80",
        "NO_COLOR": "1",
    }


def _apply_env(env: dict[str, str]) -> dict[str, str | None]:
    saved = {key: os.environ.get(key) for key in env}
    os.environ.update({key: value for key, value in env.items() if value != ""})
    for key, value in env.items():
        if value == "":
            os.environ.pop(key, None)
    # `TZ` only takes effect for `datetime.now()` after `tzset()`. Without this
    # the capture inherits the host's zone: on a machine already in
    # America/Denver the 03:00 rows deferred by accident, and on a UTC runner
    # the same rows published — which is exactly how the deferred and paused
    # rows went red on CI while passing locally.
    import time as _time

    _time.tzset()
    return saved


def _restore_env(saved: dict[str, str | None]) -> None:
    import time as _time

    for key, value in saved.items():
        if value is None:
            os.environ.pop(key, None)
        else:
            os.environ[key] = value
    _time.tzset()


def _patch_transport(pds: FakePds) -> Any:
    """Inject the fake transport into every uploader the engine builds."""
    import xpst.platforms.bluesky as bluesky_module

    original_init = bluesky_module.BlueskyUploader.__init__

    def patched_init(self: Any, config: Any) -> None:
        import httpx

        original_init(self, config)
        self.transport = httpx.MockTransport(pds.handler)

    bluesky_module.BlueskyUploader.__init__ = patched_init  # type: ignore[method-assign]
    return original_init


def _unpatch_transport(original_init: Any) -> None:
    import xpst.platforms.bluesky as bluesky_module

    bluesky_module.BlueskyUploader.__init__ = original_init  # type: ignore[method-assign]


def _substitute(value: Any, profile: Path) -> Any:
    """Replace `<PROFILE>` in a recorded argument with the real profile path.

    A media path has to be absolute (Click validates `--video` exists relative to
    the cwd), and the profile is a fresh temp dir per run, so the fixture records
    the placeholder and the replay substitutes it — in the request *and* in the
    recorded arguments, exactly as the local-surface harness does.
    """
    if isinstance(value, str):
        return value.replace("<PROFILE>", str(profile))
    if isinstance(value, list):
        return [_substitute(item, profile) for item in value]
    if isinstance(value, dict):
        return {key: _substitute(item, profile) for key, item in value.items()}
    return value


def _run_cli(scenario: dict[str, Any], profile: Path) -> tuple[Any, int]:
    from click.testing import CliRunner

    from xpst.cli import main

    argv = _substitute(scenario["argv"], profile)
    runner = CliRunner()
    result = runner.invoke(
        main,
        ["--json", "post", *argv],
        catch_exceptions=False,
    )
    payload: Any = None
    if result.stdout.strip():
        try:
            payload = json.loads(result.stdout)
        except json.JSONDecodeError:
            payload = {"__unparsed__": result.stdout}
    return payload, result.exit_code


def _run_mcp(scenario: dict[str, Any], profile: Path) -> tuple[Any, bool]:
    """Drive the real `xpst_post` handler with a real server and engine."""
    import asyncio

    from xpst.mcp import server as mcp_server

    arguments = _substitute(scenario["arguments"], profile)

    async def call() -> Any:
        # A fresh server per scenario: the engine holds the state store, the
        # cooldown ledger and the platform map, all of which are per-profile.
        # The config is loaded from the scratch profile explicitly — the server's
        # default `XPSTConfig()` is the dataclass defaults, which have no
        # accounts table at all, so every destination would read as unconnected.
        from xpst.config import XPSTConfig

        server = mcp_server.XPSTMCPServer(XPSTConfig.load())
        await server.initialize()
        return await mcp_server._handle_post(server.get_engine(), dict(arguments))

    result = asyncio.run(call())
    text = result.content[0].text
    try:
        payload = json.loads(text)
    except json.JSONDecodeError:
        payload = {"__unparsed__": text}
    # mcp 1.x spells the field `isError`, 2.x `is_error`; the wire name is the
    # same either way, so read whichever this SDK exposes.
    is_error = getattr(result, "isError", None)
    if is_error is None:
        is_error = getattr(result, "is_error", False)
    return payload, bool(is_error)


def run_scenario(root: Path, scenario: dict[str, Any]) -> dict[str, Any]:
    """Run one live post against a fresh profile and fake PDS."""
    pds = FakePds()
    pds.rate_limited = bool(scenario.get("rate_limited"))
    pds.lose_create_response = bool(scenario.get("lose_create_response"))

    profile = seed_profile(root, scenario)
    if scenario.get("seed_cooldown"):
        _seed_cooldown(profile)
    _seed_media(profile, scenario)

    original_init = _patch_transport(pds)
    env = _env_for(root, profile, scenario)
    saved = _apply_env(env)
    try:
        if scenario.get("surface", "cli") == "mcp":
            payload, exit_code = _run_mcp(scenario, profile)
        else:
            payload, exit_code = _run_cli(scenario, profile)
    finally:
        _unpatch_transport(original_init)
        _restore_env(saved)

    state_path = profile / "state.json"
    schedule_path = profile / "schedule.json"
    cooldown_path = profile / "rate_cooldowns.json"
    plans_dir = profile / "plans"
    return {
        "name": scenario["name"],
        "surface": scenario.get("surface", "cli"),
        "argv": scenario.get("argv"),
        "arguments": scenario.get("arguments"),
        "now_ms": scenario["now_ms"],
        "env": {
            key: value
            for key, value in env.items()
            if key in {"XPST_POSTING_PAUSED", "TZ"} and value
        },
        "seed": {
            "config.yaml": config_for("<PROFILE>", scenario.get("bluesky_enabled", True)),
            "credentials": (
                ["bluesky_identifier", "bluesky_app_password"]
                if scenario.get("credentials", True)
                else []
            ),
            "rate_cooldowns.json": scenario.get("seed_cooldown", False),
            "media": scenario.get("media", []),
        },
        "exit_code": exit_code,
        "stdout": mask_schedule(payload) if payload is not None else None,
        "state": mask_state(json.loads(state_path.read_text())) if state_path.exists() else None,
        "schedule": (
            mask_schedule(json.loads(schedule_path.read_text()))
            if schedule_path.exists()
            else None
        ),
        "cooldowns": (
            mask_schedule(json.loads(cooldown_path.read_text()))
            if cooldown_path.exists()
            else None
        ),
        "rate_limits": (profile / "rate_limits.json").exists(),
        "journal": (
            sorted(path.stem for path in plans_dir.glob("*.json"))
            if plans_dir.exists()
            else []
        ),
        "pds": {
            "calls": [f"{method} {path}" for method, path in pds.calls],
            "records": len(pds.records),
            "deleted": len(pds.deleted),
        },
    }


SCENARIOS: list[dict[str, Any]] = [
    {
        # A text post inside the window publishes: one record, one state row.
        "name": "post_live_text_published",
        "argv": ["--text", "hello from the seam", "--platforms", "bluesky"],
        "now_ms": INSIDE_WINDOW_MS,
    },
    {
        # A 429 defers: nothing is recorded as a post, the cooldown is written.
        "name": "post_live_text_rate_limited",
        "argv": ["--text", "throttled", "--platforms", "bluesky"],
        "now_ms": INSIDE_WINDOW_MS,
        "rate_limited": True,
    },
    {
        # A lost answer: the record landed and the client never heard.
        "name": "post_live_text_lost_answer",
        "argv": ["--text", "lost answer", "--platforms", "bluesky"],
        "now_ms": INSIDE_WINDOW_MS,
        "lose_create_response": True,
    },
    {
        # Outside the window: the post is queued, nothing is published.
        "name": "post_live_text_deferred",
        "argv": ["--text", "midnight", "--platforms", "bluesky"],
        "now_ms": OUTSIDE_WINDOW_MS,
    },
    {
        # Outside the window on a paused deployment: refused, nothing queued.
        "name": "post_live_text_paused",
        "argv": ["--text", "paused", "--platforms", "bluesky"],
        "now_ms": OUTSIDE_WINDOW_MS,
        "posting_paused": "1",
    },
    {
        # A cooldown already on disk. Python's TEXT path has no cooldown gate at
        # all (`upload_text_to_platform` never consults `rate_cooldowns`), so it
        # publishes anyway — the row records that, and the Rust test asserts the
        # opposite (refused, zero provider calls) as a named divergence.
        "name": "post_live_text_cooldown",
        "argv": ["--text", "blocked", "--platforms", "bluesky"],
        "now_ms": INSIDE_WINDOW_MS,
        "seed_cooldown": True,
    },
    {
        # A requested-but-unconnected destination: the account is disabled, so
        # nothing is attempted and the run is a SKIP, not a refusal (R3).
        "name": "post_live_text_unconnected",
        "argv": ["--text", "hello", "--platforms", "bluesky"],
        "now_ms": INSIDE_WINDOW_MS,
        "bluesky_enabled": False,
    },
    {
        # The same, outside the window: nothing publishable, so nothing is
        # queued either — the window's precondition is "would anything publish?".
        "name": "post_live_text_unconnected_at_three_am",
        "argv": ["--text", "hello", "--platforms", "bluesky"],
        "now_ms": OUTSIDE_WINDOW_MS,
        "bluesky_enabled": False,
    },
    {
        # A video to a text-only destination, outside the window: the plan
        # refuses it before the window, so nothing is queued.
        "name": "post_live_video_at_three_am",
        "argv": [
            "--video",
            "<PROFILE>/clip.mp4",
            "--caption",
            "a clip",
            "--platforms",
            "bluesky",
        ],
        "now_ms": OUTSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
    },
    {
        # A video to a text-only destination, inside the window: refused by the
        # content contract, nothing uploaded.
        "name": "post_live_video_refused",
        "argv": [
            "--video",
            "<PROFILE>/clip.mp4",
            "--caption",
            "a clip",
            "--platforms",
            "bluesky",
        ],
        "now_ms": INSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
    },
    {
        # Bluesky enabled, no app password: a per-destination auth failure, not a
        # preflight refusal — the document and the exit code are the engine's.
        "name": "post_live_text_no_credential",
        "argv": ["--text", "hello", "--platforms", "bluesky"],
        "now_ms": INSIDE_WINDOW_MS,
        "credentials": False,
    },
    {
        # A per-destination caption override: the copy each destination received
        # is reported, so an override is visible in the outcome.
        "name": "post_live_text_override",
        "argv": [
            "--text",
            "shared body",
            "--caption-for",
            "bluesky=bluesky copy",
            "--platforms",
            "bluesky",
        ],
        "now_ms": INSIDE_WINDOW_MS,
    },
    # ── The MCP surface ────────────────────────────────────────────────────
    # The tool's document is not the CLI's: `results.<p>` is the whole
    # UploadResult, the caption is the whole body, `target_source` and
    # `quota_blocked` are always present.
    {
        "name": "post_live_mcp_text_published",
        "surface": "mcp",
        "arguments": {"text": "hello from the seam", "platforms": ["bluesky"]},
        "now_ms": INSIDE_WINDOW_MS,
    },
    {
        "name": "post_live_mcp_text_rate_limited",
        "surface": "mcp",
        "arguments": {"text": "throttled", "platforms": ["bluesky"]},
        "now_ms": INSIDE_WINDOW_MS,
        "rate_limited": True,
    },
    {
        "name": "post_live_mcp_text_lost_answer",
        "surface": "mcp",
        "arguments": {"text": "lost answer", "platforms": ["bluesky"]},
        "now_ms": INSIDE_WINDOW_MS,
        "lose_create_response": True,
    },
    {
        "name": "post_live_mcp_text_deferred",
        "surface": "mcp",
        "arguments": {"text": "midnight", "platforms": ["bluesky"]},
        "now_ms": OUTSIDE_WINDOW_MS,
    },
    {
        "name": "post_live_mcp_text_paused",
        "surface": "mcp",
        "arguments": {"text": "paused", "platforms": ["bluesky"]},
        "now_ms": OUTSIDE_WINDOW_MS,
        "posting_paused": "1",
    },
    {
        "name": "post_live_mcp_text_unconnected",
        "surface": "mcp",
        "arguments": {"text": "hello", "platforms": ["bluesky"]},
        "now_ms": INSIDE_WINDOW_MS,
        "bluesky_enabled": False,
    },
    {
        "name": "post_live_mcp_text_no_credential",
        "surface": "mcp",
        "arguments": {"text": "hello", "platforms": ["bluesky"]},
        "now_ms": INSIDE_WINDOW_MS,
        "credentials": False,
    },
    {
        "name": "post_live_mcp_text_override",
        "surface": "mcp",
        "arguments": {
            "text": "shared body",
            "overrides": {"bluesky": {"text": "bluesky copy"}},
            "platforms": ["bluesky"],
        },
        "now_ms": INSIDE_WINDOW_MS,
    },
]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="write the fixture")
    parser.add_argument(
        "--out",
        default=str(
            Path(__file__).resolve().parents[2]
            / "crates/xpst-publish/tests/fixtures/python_post_live.json"
        ),
    )
    args = parser.parse_args(argv)

    root = Path(tempfile.mkdtemp(prefix="xpst-post-live-"))
    try:
        (root / "bin").mkdir(parents=True, exist_ok=True)
        for name in ("ffmpeg", "ffprobe", "yt-dlp"):
            stub = root / "bin" / name
            stub.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            stub.chmod(0o755)

        rows = []
        for scenario in SCENARIOS:
            row = run_scenario(root, scenario)
            rows.append(row)
            print(
                f"{row['name']}: exit {row['exit_code']}, "
                f"records {row['pds']['records']}, "
                f"state {'yes' if row['state'] else 'no'}, "
                f"schedule {'yes' if row['schedule'] else 'no'}, "
                f"journal {len(row['journal'])}",
                file=sys.stderr,
            )
    finally:
        shutil.rmtree(root, ignore_errors=True)

    document = {
        "note": (
            "Captured by xtask/scripts/capture_post_live.py from the shipped Python "
            "engine driving `xpst post` (and the `xpst_post` MCP handler) in-process "
            "against an httpx.MockTransport that emulates the five AT Protocol "
            "endpoints. The clock is pinned through XPST_NOW_MS and the zone through "
            "TZ=America/Denver; entry ids and every clock stamp are masked. Nothing "
            "here reached a network or a real account."
        ),
        "environment": {"TZ": "America/Denver", "COLUMNS": "80", "NO_COLOR": "1"},
        "scenarios": rows,
    }
    text = json.dumps(document, indent=2, sort_keys=True) + "\n"
    if args.write:
        out = Path(args.out)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(text, encoding="utf-8")
        print(f"wrote {out} ({len(rows)} scenarios)", file=sys.stderr)
    else:
        print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
