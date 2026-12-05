"""Capture the live `post` path's payloads from the shipped Python engine.

The dry run's fixture (`capture_local_surface.py`) proves the *plan*. This script
proves the *publish*: it drives the real `xpst post` command in-process against an
`httpx.MockTransport` that emulates the five AT Protocol endpoints the Bluesky
adapter calls, and records the JSON document the command prints plus the state it
leaves behind.

Why in-process rather than a subprocess: the transport has to be injected into the
`BlueskyUploader` the engine builds, and a subprocess cannot be monkeypatched from
outside. `CliRunner` runs the real Click command with the real engine; only the
socket is replaced.

What is recorded per scenario:

* ``stdout`` — the parsed `--json` document, exactly as the command printed it;
* ``exit_code``;
* ``state`` — `state.json` after the run, with the clock fields masked;
* ``schedule`` — `schedule.json` after the run (a deferral writes one);
* ``cooldowns`` — `rate_cooldowns.json` after the run (a 429 writes one);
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
CONFIG = f"""\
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
    enabled: true
    identifier: {IDENTIFIER}
    service: {SERVICE}
"""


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


def seed_profile(root: Path, name: str) -> Path:
    """A fresh scratch profile with Bluesky enabled and an app password stored.

    One profile per scenario: a shared one would carry the previous scenario's
    `state.json` and `schedule.json` into the next, which is how a "paused queues
    nothing" row silently recorded a queue.
    """
    profile = root / name
    if profile.exists():
        shutil.rmtree(profile)
    (profile / "credentials").mkdir(parents=True, exist_ok=True)
    (profile / "config.yaml").write_text(
        CONFIG.replace("PROFILE", str(profile)), encoding="utf-8"
    )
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


def run_scenario(root: Path, scenario: dict[str, Any]) -> dict[str, Any]:
    """Run one `xpst post` invocation against a fresh profile and fake PDS."""
    from click.testing import CliRunner

    import xpst.platforms.bluesky as bluesky_module
    from xpst.cli import main

    pds = FakePds()
    pds.rate_limited = bool(scenario.get("rate_limited"))
    pds.lose_create_response = bool(scenario.get("lose_create_response"))

    profile = seed_profile(root, scenario["name"])
    if scenario.get("seed_cooldown"):
        # A cooldown already on disk: the gate must refuse and the PDS must not
        # be asked to create anything.
        #
        # The window is anchored to the REAL clock, not the pinned one: the
        # shipped `CooldownStore` measures `remaining_s` against `time.time()`
        # (only the posting window honours `XPST_NOW_MS`), so a stamp derived
        # from the pinned instant would already be in the past and the row would
        # publish — proving nothing.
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

    # Inject the fake transport into every uploader the engine builds.
    original_init = bluesky_module.BlueskyUploader.__init__

    def patched_init(self: Any, config: Any) -> None:
        import httpx

        original_init(self, config)
        self.transport = httpx.MockTransport(pds.handler)

    bluesky_module.BlueskyUploader.__init__ = patched_init  # type: ignore[method-assign]

    env = {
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

    try:
        runner = CliRunner()
        result = runner.invoke(
            main,
            ["--json", "post", *scenario["argv"]],
            catch_exceptions=False,
        )
    finally:
        bluesky_module.BlueskyUploader.__init__ = original_init  # type: ignore[method-assign]
        for key, value in saved.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
        _time.tzset()

    payload: Any = None
    if result.stdout.strip():
        try:
            payload = json.loads(result.stdout)
        except json.JSONDecodeError:
            payload = {"__unparsed__": result.stdout}

    state_path = profile / "state.json"
    schedule_path = profile / "schedule.json"
    cooldown_path = profile / "rate_cooldowns.json"
    return {
        "name": scenario["name"],
        "argv": scenario["argv"],
        "now_ms": scenario["now_ms"],
        "env": {
            key: value
            for key, value in env.items()
            if key in {"XPST_POSTING_PAUSED", "TZ"} and value
        },
        "seed": {
            "config.yaml": CONFIG.replace("PROFILE", "<PROFILE>"),
            "credentials": ["bluesky_identifier", "bluesky_app_password"],
            "rate_cooldowns.json": scenario.get("seed_cooldown", False),
        },
        "exit_code": result.exit_code,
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
                f"schedule {'yes' if row['schedule'] else 'no'}",
                file=sys.stderr,
            )
    finally:
        shutil.rmtree(root, ignore_errors=True)

    document = {
        "note": (
            "Captured by xtask/scripts/capture_post_live.py from the shipped Python "
            "engine driving `xpst post` in-process against an httpx.MockTransport that "
            "emulates the five AT Protocol endpoints. The clock is pinned through "
            "XPST_NOW_MS and the zone through TZ=America/Denver; entry ids and every "
            "clock stamp are masked. Nothing here reached a network or a real account."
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
