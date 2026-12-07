"""Capture the YouTube and X live `post` payloads from the shipped Python engine.

Tranche 5's `capture_post_live.py` proves the Bluesky seam. This script proves
the two providers tranche 6 adds, and it is deliberately a *separate* fixture:
the two surfaces' documents are not the same document, and neither are two
providers' — YouTube's row carries a video id and a mode, X's carries a tweet id
and a text length, and the failure vocabularies differ (`YOUTUBE_QUOTA_EXCEEDED`
vs `X_RATE_LIMITED`).

What it drives, in-process, with the socket replaced:

* the real `xpst post` command (`CliRunner`), for the CLI rows;
* the real `xpst_post` MCP handler, for the MCP rows;
* a fake YouTube Data API (`videos.insert` resumable: initiate → chunk →
  finalise) and a fake X API (`media/upload.json` INIT/APPEND/FINALIZE and
  `POST /2/tweets`), each an `httpx.MockTransport` that answers the *documented*
  shapes — X's media APPEND is `204` with no body, which is the defect that
  shipped once already.

Nothing here touches the network or the operator's `~/.xpst`: every path is a
scratch profile under the harness's temp dir, and the clock is pinned through
`XPST_NOW_MS` with `TZ=America/Denver` (and `tzset()`, or the pin does nothing).

Run:

    PYTHONPATH=src XPST_PYTHON=<venv>/bin/python <venv>/bin/python \
        xtask/scripts/capture_post_live_providers.py --write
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
YOUTUBE_CHANNEL = "xpst-fake-channel"
X_HANDLE = "xpst-fake-handle"
X_API_KEY = "ck-fake-for-tests"
X_API_SECRET = "cs-fake-for-tests"
X_ACCESS_TOKEN = "at-fake-for-tests"
X_ACCESS_SECRET = "as-fake-for-tests"
YOUTUBE_TOKEN = "ya29.fake-token-for-tests"

#: 2026-12-04T16:00:00Z — 09:00 in America/Denver, INSIDE the 8–23 window.
INSIDE_WINDOW_MS = 1_796_400_000_000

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
    enabled: YOUTUBE_ENABLED
    username: YOUTUBE_CHANNEL
    token_file: PROFILE/credentials/youtube_token.json
    client_secrets: PROFILE/credentials/client_secrets.json
    video_mode: shorts
  x:
    enabled: X_ENABLED
    auth_mode: api_v2
    username: X_HANDLE
    api_key: X_API_KEY
    api_secret: X_API_SECRET
    access_token: X_ACCESS_TOKEN
    access_token_secret: X_ACCESS_SECRET
  instagram:
    enabled: false
  tiktok:
    enabled: false
  bluesky:
    enabled: false
video:
  encoding:
    youtube:
      passthrough: true
    x:
      passthrough: true
"""


def config_for(profile: str, youtube_enabled: bool, x_enabled: bool) -> str:
    """The profile's `config.yaml`, with the two knobs a scenario varies."""
    return (
        CONFIG.replace("PROFILE", profile)
        .replace("YOUTUBE_ENABLED", "true" if youtube_enabled else "false")
        .replace("X_ENABLED", "true" if x_enabled else "false")
        .replace("YOUTUBE_CHANNEL", YOUTUBE_CHANNEL)
        .replace("X_HANDLE", X_HANDLE)
        .replace("X_API_KEY", X_API_KEY)
        .replace("X_API_SECRET", X_API_SECRET)
        .replace("X_ACCESS_TOKEN", X_ACCESS_TOKEN)
        .replace("X_ACCESS_TOKEN_SECRET", X_ACCESS_SECRET)
        .replace("X_ACCESS_SECRET", X_ACCESS_SECRET)
    )


class FakeYouTube:
    """The resumable `videos.insert` protocol, in memory.

    Initiate answers `200` with the session URI in `Location` and no body; a
    chunk answers `308` with the bytes held in `Range`; the finalise answers
    `200` with the video resource. A scenario can make any step fail.
    """

    def __init__(self) -> None:
        self.calls: list[tuple[str, str]] = []
        self.videos: list[str] = []
        self.rate_limited = False
        self.quota_exceeded = False
        self.lose_finalise = False
        self._held = 0

    def handler(self, request: Any) -> Any:
        import httpx

        path = request.url.path
        self.calls.append((request.method, path))
        if request.method == "POST" and path.endswith("/videos"):
            if self.rate_limited:
                return httpx.Response(429, headers={"retry-after": "900"}, text="rate limited")
            if self.quota_exceeded:
                return httpx.Response(
                    403,
                    json={
                        "error": {
                            "code": 403,
                            "message": "The request cannot be completed because you have "
                            "exceeded your quota.",
                            "errors": [{"reason": "quotaExceeded", "message": "quota"}],
                        }
                    },
                )
            return httpx.Response(
                200,
                headers={"Location": "https://upload.example/session-1"},
            )
        if request.method == "PUT":
            content_range = request.headers.get("content-range", "")
            if content_range.startswith("bytes */"):
                if self.lose_finalise:
                    raise httpx.ReadError("connection reset after the request was written")
                video_id = f"vid{len(self.videos) + 1}"
                self.videos.append(video_id)
                return httpx.Response(200, json={"kind": "youtube#video", "id": video_id})
            # A chunk: report every byte held so the driver finalises next.
            total = int(content_range.rsplit("/", 1)[-1])
            self._held = total
            return httpx.Response(
                308,
                headers={"Range": f"bytes=0-{max(total - 1, 0)}"},
            )
        return httpx.Response(404, json={"error": {"message": path}})


class FakeX:
    """The X publishing path, in memory.

    `INIT` → `202` with a media id, `APPEND` → **`204` with no body**,
    `FINALIZE` → `200` with `processing_info.state = succeeded`, and
    `POST /2/tweets` → `201` with `data.id`.
    """

    def __init__(self) -> None:
        self.calls: list[tuple[str, str]] = []
        self.tweets: list[str] = []
        self.rate_limited = False
        self.duplicate = False
        self.lose_tweet = False

    def handler(self, request: Any) -> Any:
        import httpx

        path = request.url.path
        self.calls.append((request.method, path))
        if path.endswith("/media/upload.json"):
            command = request.url.params.get("command")
            if command is None and request.headers.get("content-type", "").startswith(
                "multipart/form-data"
            ):
                command = "APPEND"
            if command is None:
                body = request.content.decode("utf-8", "replace")
                for pair in body.split("&"):
                    if pair.startswith("command="):
                        command = pair.split("=", 1)[1]
            if command == "INIT":
                return httpx.Response(202, json={"media_id": 1, "media_id_string": "1"})
            if command == "APPEND":
                # The documented answer: 204, no body at all.
                return httpx.Response(204)
            if command == "FINALIZE":
                return httpx.Response(
                    200,
                    json={
                        "media_id": 1,
                        "media_id_string": "1",
                        "processing_info": {"state": "succeeded"},
                    },
                )
            return httpx.Response(400, json={"error": f"unknown command {command}"})
        if path.endswith("/2/tweets"):
            if self.rate_limited:
                return httpx.Response(429, headers={"retry-after": "900"}, text="rate limited")
            if self.duplicate:
                return httpx.Response(
                    403,
                    json={
                        "detail": "Forbidden",
                        "errors": [{"code": 187, "message": "Status is a duplicate."}],
                    },
                )
            if self.lose_tweet:
                raise httpx.ReadError("connection reset after the request was written")
            tweet_id = f"17800000000000000{len(self.tweets) + 1}"
            self.tweets.append(tweet_id)
            return httpx.Response(201, json={"data": {"id": tweet_id}})
        return httpx.Response(404, json={"error": path})


def seed_profile(root: Path, scenario: dict[str, Any]) -> Path:
    """A fresh scratch profile for one scenario."""
    profile = root / scenario["name"]
    if profile.exists():
        shutil.rmtree(profile)
    (profile / "credentials").mkdir(parents=True, exist_ok=True)
    (profile / "config.yaml").write_text(
        config_for(
            str(profile),
            scenario.get("youtube_enabled", scenario.get("platform") == "youtube"),
            scenario.get("x_enabled", scenario.get("platform") == "x"),
        ),
        encoding="utf-8",
    )
    if scenario.get("youtube_token", True):
        (profile / "credentials" / "youtube_token.json").write_text(
            json.dumps(
                {
                    "token": YOUTUBE_TOKEN,
                    "refresh_token": "refresh-fake",
                    "client_id": "client-fake",
                    "client_secret": "secret-fake",
                    "scopes": ["https://www.googleapis.com/auth/youtube.upload"],
                }
            ),
            encoding="utf-8",
        )
    if scenario.get("client_secrets", True):
        (profile / "credentials" / "client_secrets.json").write_text(
            json.dumps(
                {
                    "installed": {
                        "client_id": "client-fake",
                        "client_secret": "secret-fake",
                        "auth_uri": "https://accounts.google.com/o/oauth2/auth",
                        "token_uri": "https://oauth2.googleapis.com/token",
                        "redirect_uris": ["http://localhost"],
                    }
                }
            ),
            encoding="utf-8",
        )
    return profile


def mask_state(document: dict[str, Any], profile: Path | None = None) -> dict[str, Any]:
    """Replace every clock stamp and the scratch profile path.

    The clock stamps are per-run by definition. The profile path is a temp dir
    that changes every capture, and it reaches the payload inside the ingest
    plan's `preflight.path` — a fixture that recorded it would be
    machine-dependent *and* would fail the public-safety scan (an absolute home
    path). Both are replaced with a placeholder the replay substitutes.
    """
    import re

    stamp = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}")
    profile_text = str(profile) if profile is not None else None

    def walk(value: Any) -> Any:
        if isinstance(value, dict):
            return {key: walk(item) for key, item in value.items()}
        if isinstance(value, list):
            return [walk(item) for item in value]
        if isinstance(value, str):
            if stamp.match(value):
                return "<STAMP>"
            if profile_text is not None and profile_text in value:
                return value.replace(profile_text, "<PROFILE>")
        return value

    return walk(document)


def _env_for(root: Path, profile: Path, scenario: dict[str, Any]) -> dict[str, str]:
    return {
        "XPST_CONFIG_DIR": str(profile),
        "XPST_NOW_MS": str(scenario["now_ms"]),
        "TZ": "America/Denver",
        "XPST_FFMPEG_PATH": str(root / "bin" / "ffmpeg"),
        "XPST_FFPROBE_PATH": str(root / "bin" / "ffprobe"),
        "XPST_YTDLP_PATH": str(root / "bin" / "yt-dlp"),
        "COLUMNS": "80",
        "NO_COLOR": "1",
    }


def _apply_env(env: dict[str, str]) -> dict[str, str | None]:
    saved = {key: os.environ.get(key) for key in env}
    os.environ.update(env)
    # `TZ` only takes effect for `datetime.now()` after `tzset()`. Without this
    # the capture inherits the host's zone and the fixture is not reproducible.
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


def _patch_transport(youtube: FakeYouTube, x: FakeX) -> dict[str, Any]:
    """Inject the fake transports into the uploaders the engine builds."""
    import xpst.platforms.x as x_module
    import xpst.platforms.youtube as youtube_module

    import authlib.integrations.httpx_client as authlib_client

    originals: dict[str, Any] = {
        "youtube_service": youtube_module.YouTubeUploader._get_service,
        "x_client": x_module.XUploader._oauth1_client,
        "authlib": authlib_client.AsyncOAuth1Client,
    }

    async def fake_service(self: Any) -> Any:
        # A profile with no token document cannot build a service. The shipped
        # engine hands every uploader a `SessionManager`, so the sentence comes
        # from `SessionManager.get_youtube_service`, which distinguishes "never
        # configured" from "present but unusable" — the stranger-install fix.
        # Reproduce BOTH branches rather than a single patched sentence: a fake
        # that always raises the `_get_service_direct` text records a document
        # the real engine never produces.
        token_file = Path(self.config.youtube.token_file)
        stored = self._session_manager.credentials.retrieve("youtube_token")
        if not stored and not token_file.exists():
            raise ValueError(
                "YouTube is not configured yet (no stored OAuth token). "
                "Run: xpst auth youtube"
            )
        if not stored and token_file.exists():
            try:
                json.loads(token_file.read_text(encoding="utf-8"))
            except Exception:
                raise ValueError(
                    "YouTube credentials expired or invalid. Run: xpst auth youtube"
                ) from None
        return _FakeYouTubeService(youtube)

    def fake_oauth1(self: Any, timeout: int = 60) -> Any:
        return _FakeOAuth1Client(x)

    youtube_module.YouTubeUploader._get_service = fake_service  # type: ignore[method-assign]
    x_module.XUploader._oauth1_client = fake_oauth1  # type: ignore[method-assign]
    # The video path builds the client inline (`_upload_api_v2`), so the class
    # itself is what has to be replaced for that row.
    authlib_client.AsyncOAuth1Client = lambda *args, **kwargs: _FakeOAuth1Client(x)  # type: ignore[assignment]
    return originals


def _unpatch_transport(originals: dict[str, Any]) -> None:
    import authlib.integrations.httpx_client as authlib_client
    import xpst.platforms.x as x_module
    import xpst.platforms.youtube as youtube_module

    youtube_module.YouTubeUploader._get_service = originals["youtube_service"]  # type: ignore[method-assign]
    x_module.XUploader._oauth1_client = originals["x_client"]  # type: ignore[method-assign]
    authlib_client.AsyncOAuth1Client = originals["authlib"]  # type: ignore[assignment]


class _FakeYouTubeService:
    """The `service.videos().insert(...)` surface the uploader calls."""

    def __init__(self, fake: FakeYouTube) -> None:
        self._fake = fake

    def videos(self) -> "_FakeVideos":
        return _FakeVideos(self._fake)


class _FakeVideos:
    def __init__(self, fake: FakeYouTube) -> None:
        self._fake = fake

    def insert(self, **kwargs: Any) -> "_FakeInsertRequest":
        return _FakeInsertRequest(self._fake, kwargs)


class _FakeInsertRequest:
    """A `googleapiclient` request whose `next_chunk()` drives the fake."""

    def __init__(self, fake: FakeYouTube, kwargs: dict[str, Any]) -> None:
        self._fake = fake
        self._kwargs = kwargs
        self._done = False

    def next_chunk(self) -> tuple[Any, Any]:
        import httpx

        if self._done:
            return None, None
        self._done = True
        media = self._kwargs.get("media_body")
        total = 0
        if media is not None:
            try:
                total = int(media.size())
            except Exception:  # noqa: BLE001 - a fake media body may not report one
                total = 0
        transport = httpx.MockTransport(self._fake.handler)
        with httpx.Client(transport=transport) as client:
            init = client.post(
                "https://www.googleapis.com/upload/youtube/v3/videos",
                params={"uploadType": "resumable", "part": "snippet,status"},
                json=self._kwargs.get("body") or {},
            )
            if init.status_code >= 400:
                _raise_http_error(init)
            session = init.headers["location"]
            chunk = client.put(
                session,
                headers={"Content-Range": f"bytes 0-{max(total - 1, 0)}/{total}"},
                content=b"x" * total,
            )
            if chunk.status_code >= 400:
                _raise_http_error(chunk)
            final = client.put(
                session,
                headers={"Content-Range": f"bytes */{total}"},
                content=b"",
            )
            if final.status_code >= 400:
                _raise_http_error(final)
            return None, final.json()


def _raise_http_error(response: Any) -> None:
    """Raise the way `googleapiclient` does: an `HttpError` carrying the response.

    `HttpError.__init__(resp, content, uri=None)` — the first positional is the
    `httpx.Response` (it only needs `.status`/`.reason`), the second the body
    bytes. The uploader reads `e.resp` for a `Retry-After` header, so the
    response object is what has to be passed.
    """
    from googleapiclient.errors import HttpError

    # `HttpError` reads `.status` and `.reason` off its first argument, so the
    # fake response is given the two attributes a `httplib2.Response` has.
    response.status = response.status_code
    response.reason = response.reason_phrase
    raise HttpError(response, response.content)


class _FakeOAuth1Client:
    """The `authlib` OAuth 1.0a client surface the X uploader calls."""

    def __init__(self, fake: FakeX) -> None:
        self._fake = fake
        self._client: Any = None

    async def __aenter__(self) -> "_FakeOAuth1Client":
        import httpx

        self._client = httpx.AsyncClient(transport=httpx.MockTransport(self._fake.handler))
        return self

    async def __aexit__(self, *exc: Any) -> None:
        if self._client is not None:
            await self._client.aclose()

    async def post(self, url: str, **kwargs: Any) -> Any:
        return await self._client.post(url, **kwargs)


def _substitute(value: Any, profile: Path) -> Any:
    """Replace `<PROFILE>` in a recorded argument with the real profile path."""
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
    result = runner.invoke(main, ["--json", "post", *argv], catch_exceptions=False)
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
    is_error = getattr(result, "isError", None)
    if is_error is None:
        is_error = getattr(result, "is_error", False)
    return payload, bool(is_error)


def run_scenario(root: Path, scenario: dict[str, Any]) -> dict[str, Any]:
    """Run one live post against a fresh profile and fake APIs."""
    youtube = FakeYouTube()
    youtube.rate_limited = bool(scenario.get("youtube_rate_limited"))
    youtube.quota_exceeded = bool(scenario.get("youtube_quota_exceeded"))
    youtube.lose_finalise = bool(scenario.get("youtube_lose_finalise"))
    x = FakeX()
    x.rate_limited = bool(scenario.get("x_rate_limited"))
    x.duplicate = bool(scenario.get("x_duplicate"))
    x.lose_tweet = bool(scenario.get("x_lose_tweet"))

    profile = seed_profile(root, scenario)
    for name in scenario.get("media", []):
        target = profile / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(b"not really a video")

    originals = _patch_transport(youtube, x)
    env = _env_for(root, profile, scenario)
    saved = _apply_env(env)
    try:
        if scenario.get("surface", "cli") == "mcp":
            payload, exit_code = _run_mcp(scenario, profile)
        else:
            payload, exit_code = _run_cli(scenario, profile)
    finally:
        _unpatch_transport(originals)
        _restore_env(saved)

    state_path = profile / "state.json"
    cooldown_path = profile / "rate_cooldowns.json"
    return {
        "name": scenario["name"],
        "surface": scenario.get("surface", "cli"),
        "argv": scenario.get("argv"),
        "arguments": scenario.get("arguments"),
        "now_ms": scenario["now_ms"],
        "env": {"TZ": "America/Denver"},
        "seed": {
            "config.yaml": config_for(
                "<PROFILE>",
                scenario.get("youtube_enabled", scenario.get("platform") == "youtube"),
                scenario.get("x_enabled", scenario.get("platform") == "x"),
            ),
            "youtube_token": scenario.get("youtube_token", True),
            "client_secrets": scenario.get("client_secrets", True),
            "media": scenario.get("media", []),
        },
        "exit_code": exit_code,
        "stdout": mask_state(payload, profile) if payload is not None else None,
        "state": (
            mask_state(json.loads(state_path.read_text()), profile)
            if state_path.exists()
            else None
        ),
        "cooldowns": (
            mask_state(json.loads(cooldown_path.read_text()), profile)
            if cooldown_path.exists()
            else None
        ),
        "rate_limits": (profile / "rate_limits.json").exists(),
        "youtube": {
            "calls": [f"{method} {path}" for method, path in youtube.calls],
            "videos": len(youtube.videos),
        },
        "x": {
            "calls": [f"{method} {path}" for method, path in x.calls],
            "tweets": len(x.tweets),
        },
    }


SCENARIOS: list[dict[str, Any]] = [
    # ── YouTube ────────────────────────────────────────────────────────────
    {
        # A video inside the window publishes: one video, one state row.
        "name": "post_live_youtube_published",
        "platform": "youtube",
        "argv": [
            "--video",
            "<PROFILE>/clip.mp4",
            "--caption",
            "a clip",
            "--platforms",
            "youtube",
            "--shorts",
        ],
        "now_ms": INSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
    },
    {
        # A 429 on the initiate: the uploader's own failure, nothing published.
        "name": "post_live_youtube_rate_limited",
        "platform": "youtube",
        "argv": [
            "--video",
            "<PROFILE>/clip.mp4",
            "--caption",
            "throttled",
            "--platforms",
            "youtube",
            "--shorts",
        ],
        "now_ms": INSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
        "youtube_rate_limited": True,
    },
    {
        # A spent daily quota: 403 with a structured reason, permanent.
        "name": "post_live_youtube_quota",
        "platform": "youtube",
        "argv": [
            "--video",
            "<PROFILE>/clip.mp4",
            "--caption",
            "quota",
            "--platforms",
            "youtube",
            "--shorts",
        ],
        "now_ms": INSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
        "youtube_quota_exceeded": True,
    },
    {
        # A lost finalise: the video may be live, so the row is unverified.
        "name": "post_live_youtube_lost_answer",
        "platform": "youtube",
        "argv": [
            "--video",
            "<PROFILE>/clip.mp4",
            "--caption",
            "lost",
            "--platforms",
            "youtube",
            "--shorts",
        ],
        "now_ms": INSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
        "youtube_lose_finalise": True,
    },
    {
        # No token document: the uploader's own auth failure, exit 3.
        "name": "post_live_youtube_no_credential",
        "platform": "youtube",
        "argv": [
            "--video",
            "<PROFILE>/clip.mp4",
            "--caption",
            "no token",
            "--platforms",
            "youtube",
            "--shorts",
        ],
        "now_ms": INSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
        "youtube_token": False,
        "client_secrets": False,
    },
    # ── X ──────────────────────────────────────────────────────────────────
    {
        # A text post publishes: one tweet, one state row.
        "name": "post_live_x_text_published",
        "platform": "x",
        "argv": ["--text", "hello from x", "--platforms", "x"],
        "now_ms": INSIDE_WINDOW_MS,
    },
    {
        # A video post: INIT → APPEND (204, no body) → FINALIZE → POST /2/tweets.
        "name": "post_live_x_video_published",
        "platform": "x",
        "argv": [
            "--video",
            "<PROFILE>/clip.mp4",
            "--caption",
            "a clip",
            "--platforms",
            "x",
        ],
        "now_ms": INSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
    },
    {
        # A 429: the uploader's own rate-limit failure.
        "name": "post_live_x_rate_limited",
        "platform": "x",
        "argv": ["--text", "throttled", "--platforms", "x"],
        "now_ms": INSIDE_WINDOW_MS,
        "x_rate_limited": True,
    },
    {
        # A duplicate: X answers 403 with its own code 187.
        "name": "post_live_x_duplicate",
        "platform": "x",
        "argv": ["--text", "same text", "--platforms", "x"],
        "now_ms": INSIDE_WINDOW_MS,
        "x_duplicate": True,
    },
    {
        # A lost answer: the tweet may exist, so the row is unverified.
        "name": "post_live_x_lost_answer",
        "platform": "x",
        "argv": ["--text", "lost answer", "--platforms", "x"],
        "now_ms": INSIDE_WINDOW_MS,
        "x_lose_tweet": True,
    },
    # ── The MCP surface ────────────────────────────────────────────────────
    {
        "name": "post_live_mcp_youtube_published",
        "surface": "mcp",
        "platform": "youtube",
        "arguments": {
            "video_path": "<PROFILE>/clip.mp4",
            "caption": "a clip",
            "platforms": ["youtube"],
            "video_mode": "shorts",
        },
        "now_ms": INSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
    },
    {
        "name": "post_live_mcp_x_text_published",
        "surface": "mcp",
        "platform": "x",
        "arguments": {"text": "hello from x", "platforms": ["x"]},
        "now_ms": INSIDE_WINDOW_MS,
    },
    {
        "name": "post_live_mcp_x_rate_limited",
        "surface": "mcp",
        "platform": "x",
        "arguments": {"text": "throttled", "platforms": ["x"]},
        "now_ms": INSIDE_WINDOW_MS,
        "x_rate_limited": True,
    },
    {
        "name": "post_live_mcp_youtube_no_credential",
        "surface": "mcp",
        "platform": "youtube",
        "arguments": {
            "video_path": "<PROFILE>/clip.mp4",
            "caption": "no token",
            "platforms": ["youtube"],
            "video_mode": "shorts",
        },
        "now_ms": INSIDE_WINDOW_MS,
        "media": ["clip.mp4"],
        "youtube_token": False,
        "client_secrets": False,
    },
]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="write the fixture")
    parser.add_argument(
        "--out",
        default=str(
            Path(__file__).resolve().parents[2]
            / "crates/xpst-publish/tests/fixtures/python_post_live_providers.json"
        ),
    )
    args = parser.parse_args(argv)

    root = Path(tempfile.mkdtemp(prefix="xpst-post-providers-"))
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
                f"youtube {row['youtube']['videos']}, x {row['x']['tweets']}, "
                f"state {'yes' if row['state'] else 'no'}",
                file=sys.stderr,
            )
    finally:
        shutil.rmtree(root, ignore_errors=True)

    document = {
        "note": (
            "Captured by xtask/scripts/capture_post_live_providers.py from the shipped "
            "Python engine driving `xpst post` (and the `xpst_post` MCP handler) "
            "in-process against httpx.MockTransport fakes of the YouTube Data API "
            "(resumable videos.insert) and the X API (media/upload.json INIT/APPEND/"
            "FINALIZE and POST /2/tweets). X's media APPEND answers 204 with no body, "
            "which is the documented shape. The clock is pinned through XPST_NOW_MS and "
            "the zone through TZ=America/Denver; every clock stamp is masked. Nothing "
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
