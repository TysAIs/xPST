#!/usr/bin/env python3
"""Capture the shipped `refresh-tokens` contract for the Rust port.

`crates/xpst-cli/src/commands/refresh_tokens.rs` is a port of
`src/xpst/cli.py::refresh_tokens` → `src/xpst/token_refresh.py`. The port is held
to this capture rather than to a reading of the Python source, because the
accept/reject set, the retry arithmetic and the exact report document are the
wire contract an operator (and a cron job) sees.

    PYTHONPATH=src python xtask/scripts/capture_refresh_tokens.py

What is recorded:

* `constants` — the module's own defaults and the credential-redaction patterns,
  read out of the shipped module rather than retyped. The Rust tables are
  asserted against these, so a Python change fails the Rust test instead of
  silently widening the redactor.
* `due_rows` — one row per (profile, now, force, lead) tuple: which platforms
  `due_platforms` selects and why. This is the whole "nothing happens when
  nothing is due" contract, and it is pure local logic.
* `redact_rows` — the redactor over an adversarial corpus. A credential-shaped
  string that survives redaction is a leak, so this is the security surface.
* `run_rows` — a full `refresh_due_tokens` run with a stubbed driver map: the
  report document, the attempt counts, the backoff schedule the sleeper was
  asked for, and the persisted `token_refresh.json` bytes.

**No network, no real credential.** Every driver is a stub that either succeeds
or raises a scripted exception; the sleeper records the delays instead of
sleeping. Nothing under the real `~/.xpst` is read or written — each row gets a
throwaway config dir.
"""

from __future__ import annotations

import contextlib
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "crates" / "xpst-cli" / "tests" / "fixtures" / "python_refresh_contract.json"

sys.path.insert(0, str(ROOT / "src"))


def _write_config(profile: Path, accounts: dict) -> None:
    """Write a minimal `config.yaml` the shipped loader accepts.

    `PROFILE` in a value is substituted with the throwaway directory, so a
    `token_file` points inside the sandbox and never at the operator's profile.
    """
    lines = ["version: 1"]
    if accounts:
        lines.append("accounts:")
        for name, fields in accounts.items():
            lines.append(f"  {name}:")
            for key, value in fields.items():
                if isinstance(value, bool):
                    rendered = "true" if value else "false"
                elif value is None:
                    rendered = "null"
                elif isinstance(value, (int, float)):
                    rendered = str(value)
                else:
                    rendered = json.dumps(str(value).replace("PROFILE", str(profile)))
                lines.append(f"    {key}: {rendered}")
    (profile / "config.yaml").write_text("\n".join(lines) + "\n", encoding="utf-8")


@contextlib.contextmanager
def sandbox(profile: Path):
    """Point the engine at `profile` for the duration of the block.

    `XPST_CONFIG_DIR` is what `get_config_dir()` reads, and it is the only thing
    that keeps `_youtube_token_document`'s encrypted-store fallback out of the
    operator's real `~/.xpst`. Without it an "empty profile" row silently reads
    the live token and reports a platform as due.
    """
    previous = os.environ.get("XPST_CONFIG_DIR")
    os.environ["XPST_CONFIG_DIR"] = str(profile)
    try:
        yield
    finally:
        if previous is None:
            os.environ.pop("XPST_CONFIG_DIR", None)
        else:
            os.environ["XPST_CONFIG_DIR"] = previous


def _youtube_token(
    profile: Path, *, expires_in: float | None, refresh: bool, now: float
) -> None:
    """Write a Google authorized-user token document at the configured path.

    `expires_in` is measured from the row's own fixed clock (`now`), not from
    the wall clock: a fixture captured at a fixed instant must not depend on
    when it was captured, or every row drifts as the real clock advances.
    """
    document = {
        "token": "ya29.PLACEHOLDER-ACCESS-TOKEN",
        "client_id": "placeholder.apps.googleusercontent.com",
        "client_secret": "PLACEHOLDER-CLIENT-SECRET",
        "scopes": ["https://www.googleapis.com/auth/youtube.upload"],
    }
    if refresh:
        document["refresh_token"] = "1//PLACEHOLDER-REFRESH-TOKEN"
    if expires_in is not None:
        import datetime

        moment = datetime.datetime.fromtimestamp(
            now + expires_in, datetime.timezone.utc
        )
        document["expiry"] = moment.isoformat().replace("+00:00", "Z")
    path = profile / "youtube_token.json"
    path.write_text(json.dumps(document, indent=2), encoding="utf-8")
    path.chmod(0o600)


def capture_constants() -> dict:
    from xpst import token_refresh

    return {
        "DEFAULT_MAX_ATTEMPTS": token_refresh.DEFAULT_MAX_ATTEMPTS,
        "DEFAULT_BASE_DELAY_SECONDS": token_refresh.DEFAULT_BASE_DELAY_SECONDS,
        "DEFAULT_DEADLINE_SECONDS": token_refresh.DEFAULT_DEADLINE_SECONDS,
        "DEFAULT_REFRESH_LEAD_SECONDS": token_refresh.DEFAULT_REFRESH_LEAD_SECONDS,
        "REPORT_FILENAME": token_refresh.REPORT_FILENAME,
        "REFRESH_DRIVERS": sorted(token_refresh.REFRESH_DRIVERS),
        "CREDENTIAL_PATTERNS": [p.pattern for p in token_refresh._CREDENTIAL_PATTERNS],
        "SENSITIVE_KEYWORDS": list(token_refresh._SENSITIVE_KEYWORDS),
    }


def capture_redact() -> list[dict]:
    from xpst import token_refresh

    corpus = [
        "plain failure",
        "HTTP 401 from https://oauth2.googleapis.com/token",
        "access_token=ya29.a0AfH6SMBxxxxxxxx&expires_in=3599",
        "refresh_token=1//0gABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "client_secret=GOCSPX-abcdefghijklmnop",
        "Authorization: Bearer ya29.a0AfH6SMBxxxxxxxx",
        "IGQVJXc2VjcmV0VG9rZW5WYWx1ZQ",
        "EAAJZC9ZBZBZBZBZBZBZBZBZBZBZBZBZBZBZBZ",
        "THabcdefghijklmnop",
        "page_access_token=EAAJZC9ZBZBZBZBZBZBZBZBZBZBZBZBZBZBZBZ",
        "line one\nline two",
        "  padded  ",
        "x" * 400,
        "token=abc&secret=def&password=ghi",
        "no credentials here at all",
        "",
    ]
    rows = []
    for text in corpus:
        rows.append(
            {
                "input": text,
                "output": token_refresh.redact(text),
                "output_limit_20": token_refresh.redact(text, limit=20),
            }
        )
    return rows


def capture_due() -> list[dict]:
    """`due_platforms` over a grid of profiles and clocks."""
    from xpst.config import XPSTConfig
    from xpst import token_refresh

    rows = []
    now = 1_800_000_000.0

    def row(name: str, accounts: dict, *, token: dict | None, force: bool, lead: float):
        profile = Path(tempfile.mkdtemp(prefix="xpst-refresh-due-"))
        try:
            _write_config(profile, accounts)
            if token is not None:
                _youtube_token(
                    profile,
                    expires_in=token.get("expires_in"),
                    refresh=token.get("refresh", False),
                    now=now,
                )
            with sandbox(profile):
                config = XPSTConfig.load(str(profile / "config.yaml"))
                due = token_refresh.due_platforms(
                    config, None, now=now, force=force, lead_seconds=lead
                )
            rows.append(
                {
                    "name": name,
                    "force": force,
                    "lead_seconds": lead,
                    "due": due,
                }
            )
        finally:
            shutil.rmtree(profile, ignore_errors=True)

    empty: dict = {}
    youtube_only = {"youtube": {"enabled": True, "token_file": "PROFILE/youtube_token.json"}}

    row("empty_profile", empty, token=None, force=False, lead=900.0)
    row("empty_profile_forced", empty, token=None, force=True, lead=900.0)
    row(
        "youtube_no_token_document",
        youtube_only,
        token=None,
        force=False,
        lead=900.0,
    )
    row(
        "youtube_token_no_refresh_token",
        youtube_only,
        token={"expires_in": -60, "refresh": False},
        force=False,
        lead=900.0,
    )
    row(
        "youtube_expired_with_refresh",
        youtube_only,
        token={"expires_in": -60, "refresh": True},
        force=False,
        lead=900.0,
    )
    row(
        "youtube_expiring_inside_lead",
        youtube_only,
        token={"expires_in": 600, "refresh": True},
        force=False,
        lead=900.0,
    )
    row(
        "youtube_expiring_outside_lead",
        youtube_only,
        token={"expires_in": 3600, "refresh": True},
        force=False,
        lead=900.0,
    )
    row(
        "youtube_forced_with_refresh",
        youtube_only,
        token={"expires_in": 3600, "refresh": True},
        force=True,
        lead=900.0,
    )
    row(
        "youtube_disabled_account",
        {"youtube": {"enabled": False, "token_file": "PROFILE/youtube_token.json"}},
        token={"expires_in": -60, "refresh": True},
        force=False,
        lead=900.0,
    )
    row(
        "zero_lead_expired",
        youtube_only,
        token={"expires_in": -1, "refresh": True},
        force=False,
        lead=0.0,
    )
    return rows


def capture_runs() -> list[dict]:
    """Full `refresh_due_tokens` runs with stubbed drivers and a recording sleeper."""
    from xpst.config import XPSTConfig
    from xpst import token_refresh

    rows = []
    now = 1_800_000_000.0

    def run(
        name: str,
        *,
        accounts: dict,
        token: dict | None,
        drivers: dict,
        platforms: list[str] | None,
        max_attempts: int,
        base_delay: float,
        deadline: float,
        force: bool,
    ):
        profile = Path(tempfile.mkdtemp(prefix="xpst-refresh-run-"))
        try:
            _write_config(profile, accounts)
            if token is not None:
                _youtube_token(
                    profile,
                    expires_in=token.get("expires_in"),
                    refresh=token.get("refresh", False),
                    now=now,
                )
            with sandbox(profile):
                config = XPSTConfig.load(str(profile / "config.yaml"))
            delays: list[float] = []

            async def sleeper(delay: float) -> None:
                delays.append(delay)

            with sandbox(profile):
                report = token_refresh.refresh_due_tokens(
                    config,
                    drivers=drivers,
                    platforms=platforms,
                    max_attempts=max_attempts,
                    base_delay=base_delay,
                    deadline=deadline,
                    force=force,
                    sleep=sleeper,
                    now=now,
                )
                # `_attempt_platform` stamps `refreshed_at` with `time.time()`, not
            # the injected `now`, so the field is a wall clock and would drift
            # on every capture. Pin it to the row's own fixed instant: the
            # field's presence and type are still compared, and the Rust port
            # (which stamps the injected clock) reproduces it exactly.
            for entry in report.values():
                if entry.get("refreshed_at") is not None:
                    entry["refreshed_at"] = now
            token_refresh.save_refresh_report(config, report)
            report_file = profile / token_refresh.REPORT_FILENAME
            persisted = (
                report_file.read_text(encoding="utf-8") if report_file.exists() else None
            )
            mode = oct(report_file.stat().st_mode & 0o777) if report_file.exists() else None
            rows.append(
                {
                    "name": name,
                    # The knobs, so the Rust test replays the row with the same
                    # budget instead of assuming the module defaults.
                    "max_attempts": max_attempts,
                    "base_delay": base_delay,
                    "deadline": deadline,
                    "report": report,
                    "delays": delays,
                    "persisted": persisted,
                    "persisted_mode": mode,
                }
            )
        finally:
            shutil.rmtree(profile, ignore_errors=True)

    youtube_only = {"youtube": {"enabled": True, "token_file": "PROFILE/youtube_token.json"}}
    expired = {"expires_in": -60, "refresh": True}

    async def ok_driver(config):  # noqa: ANN001
        return None

    def failing_driver(message: str):
        async def driver(config):  # noqa: ANN001
            raise RuntimeError(message)

        return driver

    def flaky_driver(message: str, failures: int):
        """Fail `failures` times, then succeed — the retry-then-succeed shape."""
        state = {"calls": 0}

        async def driver(config):  # noqa: ANN001
            state["calls"] += 1
            if state["calls"] <= failures:
                raise RuntimeError(message)
            return None

        return driver

    run(
        "nothing_due",
        accounts=youtube_only,
        token={"expires_in": 7200, "refresh": True},
        drivers={"youtube": ok_driver},
        platforms=None,
        max_attempts=3,
        base_delay=1.0,
        deadline=30.0,
        force=False,
    )
    run(
        "one_success",
        accounts=youtube_only,
        token=expired,
        drivers={"youtube": ok_driver},
        platforms=None,
        max_attempts=3,
        base_delay=1.0,
        deadline=30.0,
        force=False,
    )
    run(
        "retry_then_success",
        accounts=youtube_only,
        token=expired,
        drivers={"youtube": flaky_driver("HTTP 401 access_token=ya29.SECRETVALUE", 2)},
        platforms=None,
        max_attempts=3,
        base_delay=1.0,
        deadline=30.0,
        force=False,
    )
    run(
        "exhausted_attempts",
        accounts=youtube_only,
        token=expired,
        drivers={"youtube": failing_driver("boom")},
        platforms=None,
        max_attempts=3,
        base_delay=1.0,
        deadline=30.0,
        force=False,
    )
    run(
        "deadline_exhausted",
        accounts=youtube_only,
        token=expired,
        drivers={"youtube": failing_driver("boom")},
        platforms=None,
        max_attempts=10,
        base_delay=1.0,
        deadline=2.0,
        force=False,
    )
    run(
        "single_attempt",
        accounts=youtube_only,
        token=expired,
        drivers={"youtube": failing_driver("boom")},
        platforms=None,
        max_attempts=1,
        base_delay=1.0,
        deadline=30.0,
        force=False,
    )
    run(
        "explicit_platform_not_due",
        accounts=youtube_only,
        token={"expires_in": 7200, "refresh": True},
        drivers={"youtube": ok_driver},
        platforms=["youtube"],
        max_attempts=3,
        base_delay=1.0,
        deadline=30.0,
        force=False,
    )
    run(
        "explicit_platform_without_driver",
        accounts=youtube_only,
        token=expired,
        drivers={},
        platforms=["youtube"],
        max_attempts=3,
        base_delay=1.0,
        deadline=30.0,
        force=False,
    )
    run(
        "forced",
        accounts=youtube_only,
        token={"expires_in": 7200, "refresh": True},
        drivers={"youtube": ok_driver},
        platforms=None,
        max_attempts=3,
        base_delay=1.0,
        deadline=30.0,
        force=True,
    )
    return rows


def main() -> None:
    fixture = {
        "captured_from": "src/xpst/token_refresh.py",
        "captured_with": "python xtask/scripts/capture_refresh_tokens.py",
        "constants": capture_constants(),
        "redact_rows": capture_redact(),
        "due_rows": capture_due(),
        "run_rows": capture_runs(),
    }
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps(fixture, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(
        f"wrote {FIXTURE.relative_to(ROOT)}: "
        f"{len(fixture['redact_rows'])} redact, "
        f"{len(fixture['due_rows'])} due, "
        f"{len(fixture['run_rows'])} run rows"
    )


if __name__ == "__main__":
    main()
