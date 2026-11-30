#!/usr/bin/env python3
"""Capture the shipped Python engine's behaviour for `dashboard` and `ui`.

Both commands are long-running servers, so a one-shot stdout comparison cannot
prove parity. This script is a **process harness**: for each scenario it spawns
the real `python -m xpst <command>` against a scratch profile, waits for the
port to accept, probes the routes it names, sends the scenario's signal, and
records the exit code, stdout and stderr.

    PYTHONPATH=src XPST_PYTHON=<venv>/bin/python \
        python xtask/scripts/capture_server_launch.py

    # compare both engines over the same scenarios (what CI runs)
    PYTHONPATH=src XPST_PYTHON=<venv>/bin/python \
        python xtask/scripts/capture_server_launch.py --check-with target/debug/xpst

`crates/xpst-cli/tests/server_launch.rs` replays the checked-in fixture against
the Rust binary the same way.

Determinism: every value that is a property of the machine rather than of the
engine is masked before it is recorded, and the same masks are applied to the
Rust output before comparison:

* `[MM/DD/YY HH:MM:SS]` → `[STAMP]` (Rich's log stamp);
* `[<pid>]` → `[PID]` (uvicorn's process lines);
* `127.0.0.1:<ephemeral>` → `127.0.0.1:CLIENT` (the access log's peer);
* `:<port>` → `:PORT` (the port the harness picked);
* the scratch profile path → `<PROFILE>`.

The environment is pinned (`PINNED_ENV`): `TZ`, `LC_ALL`, `LANG`,
`PYTHONHASHSEED`, `COLUMNS=80` (Rich wraps at the console width) and
`XPST_DISABLE_AUTH_WARM=1` (the live-auth warm-up probes every configured
platform in a background thread; the Rust engine has no live prober, so the
warm-up is a recorded deviation rather than a compared behaviour).

The script refuses to write a fixture with no scenarios, and the Rust test pins
the scenario count, so an emptied fixture cannot turn the parity test into a
no-op.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
FIXTURE = REPO / "crates/xpst-cli/tests/fixtures/server_launch.json"

#: The environment both engines run under, whatever the caller inherited.
PINNED_ENV = {
    "TZ": "UTC",
    "LC_ALL": "C",
    "LANG": "C",
    "PYTHONHASHSEED": "0",
    "PYTHONUNBUFFERED": "1",
    "NO_COLOR": "1",
    "TERM": "dumb",
    "COLUMNS": "80",
    # The warm-up is the one startup behaviour the Rust engine does not have
    # (no live prober yet); pinning it off makes the rest of the block
    # comparable instead of racing a background thread.
    "XPST_DISABLE_AUTH_WARM": "1",
}

_STAMP = re.compile(r"^\[\d\d/\d\d/\d\d \d\d:\d\d:\d\d\]", re.M)
#: The blank time column `LogRender(omit_repeated_times=True)` writes.
_OMITTED_STAMP = re.compile(
    r"^ {20}(?=(?:INFO|WARNING|ERROR|DEBUG|CRITICAL) )", re.M
)
#: The same blank column, but the level is padded to eight cells and followed
#: by one space, so the message starts at column 29.
_OMITTED_STAMP_PADDED = re.compile(
    r"^ {20}(?=(?:INFO|WARNING|ERROR|DEBUG|CRITICAL) +\S)", re.M
)
_PID = re.compile(r"\[\d+\]")
#: The readiness payload's `"pid": <n>` (the JSON line, not the log block).
_JSON_PID = re.compile(r'"pid": \d+')
_CLIENT = re.compile(r"127\.0\.0\.1:\d+")
_PORT = re.compile(r":\d{4,5}\b")

#: How long to wait for the socket to accept before giving up.
LISTEN_TIMEOUT_S = 30.0
#: How long to wait for the process to exit after the signal.
EXIT_TIMEOUT_S = 25.0


def free_port() -> int:
    """A TCP port that was free at the moment of asking."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_for_port(
    host: str, port: int, proc: subprocess.Popen, timeout: float = LISTEN_TIMEOUT_S
) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return False
        try:
            with socket.create_connection((host, port), timeout=0.3):
                return True
        except OSError:
            time.sleep(0.05)
    return False


def probe(host: str, port: int, path: str) -> dict:
    """One GET, recorded as status + body digest + body text."""
    url = f"http://{host}:{port}{path}"
    try:
        with urllib.request.urlopen(url, timeout=10) as response:
            body = response.read()
            return {
                "path": path,
                "status": response.status,
                "sha256": hashlib.sha256(body).hexdigest(),
                "body": body.decode("utf-8", "replace")[:400],
            }
    except urllib.error.HTTPError as error:
        body = error.read()
        return {
            "path": path,
            "status": error.code,
            "sha256": hashlib.sha256(body).hexdigest(),
            "body": body.decode("utf-8", "replace")[:400],
        }
    except Exception as error:  # noqa: BLE001 - a probe failure is data
        return {"path": path, "status": None, "sha256": None, "body": str(error)}


def mask(text: str, port: int, profile: str) -> str:
    """Replace every machine-specific value with its placeholder."""
    text = text.replace(profile, "<PROFILE>")
    text = text.replace(os.path.basename(profile), "<PROFILE>")
    # The wrapped path is split across two lines with a gutter; collapse the
    # continuation so the comparison is about the message, not the wrap point.
    text = re.sub(r"\n +<PROFILE>/config\.yaml +", " <PROFILE>/config.yaml", text)
    text = _STAMP.sub("[STAMP]", text)
    # `omit_repeated_times`: a record logged in the same second as the previous
    # one renders 19 blanks instead of the stamp. Whether two records land in
    # the same second is a property of the machine's speed, not of the engine,
    # so both forms mask to `[STAMP]`.
    text = _OMITTED_STAMP_PADDED.sub("[STAMP] ", text)
    text = _OMITTED_STAMP.sub("[STAMP]", text)
    text = _PID.sub("[PID]", text)
    text = _JSON_PID.sub('"pid": PID', text)
    text = _CLIENT.sub("127.0.0.1:CLIENT", text)
    text = text.replace(f":{port}", ":PORT")
    # The bind-failure line names the port twice, in uvicorn's own quoting.
    text = text.replace(f"', {port})", "', PORT)")
    return text


def seed(profile: Path, scenario: dict) -> None:
    """Write the scenario's seed files (a pre-existing config, a UI build)."""
    for relative, content in scenario.get("seed", {}).items():
        target = profile / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")
    for relative in scenario.get("seed_dirs", []):
        (profile / relative).mkdir(parents=True, exist_ok=True)


#: The scratch profile both engines are pointed at.
#:
#: A fixed path, not `mkdtemp`: a random name would appear in the "Created
#: default config at" line and every scenario would differ for a reason that has
#: nothing to do with the engine. It is short enough that Rich does not wrap it
#: (a wrapped path cannot be masked as one token), and it lives under `/tmp`
#: rather than the caller's `TMPDIR` so the fixture carries no home directory.
PROFILE_PATH = Path("/tmp/xpst-sl")


def fresh_profile() -> Path:
    """The scratch profile, wiped, so both engines see the identical directory."""
    shutil.rmtree(PROFILE_PATH, ignore_errors=True)
    PROFILE_PATH.mkdir(parents=True)
    return PROFILE_PATH


def run_scenario(scenario: dict, argv_prefix: list[str], python: str | None) -> dict:
    """Run one scenario against one engine and record what happened."""
    profile = fresh_profile()
    seed(profile, scenario)
    port = free_port()

    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": str(profile),
        "XPST_CONFIG_DIR": str(profile),
        **PINNED_ENV,
    }
    if python is not None:
        # The Python engine imports from the checkout, never from a shared
        # editable install (which would test another tree's code).
        env["PYTHONPATH"] = str(REPO / "src")
    for key, value in scenario.get("env", {}).items():
        env[key] = value.replace("<PROFILE>", str(profile)).replace("<PORT>", str(port))

    argv = list(argv_prefix) + list(scenario["argv"]) + ["--port", str(port)]

    # A scenario may hold the port itself, to prove the bind-failure path.
    holder = None
    if scenario.get("hold_port"):
        holder = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        holder.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        holder.bind(("127.0.0.1", port))
        holder.listen(1)

    proc = subprocess.Popen(
        argv,
        cwd=str(REPO),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    host = scenario.get("connect_host", "127.0.0.1")
    if scenario.get("hold_port"):
        # The command is expected to fail on its own; wait for that instead of
        # signalling a process that is still starting up (a SIGINT mid-startup
        # would record Click's interrupt path, not the bind failure).
        listening = False
        deadline = time.monotonic() + LISTEN_TIMEOUT_S
        while time.monotonic() < deadline and proc.poll() is None:
            time.sleep(0.05)
    else:
        listening = wait_for_port(host, port, proc)
    bodies = [probe(host, port, path) for path in scenario.get("probes", [])]
    # Give the access log a moment to flush before the signal.
    time.sleep(0.3)

    signalled = None
    if proc.poll() is None:
        signalled = scenario.get("signal", "SIGINT")
        proc.send_signal(getattr(signal, signalled))
    try:
        out, err = proc.communicate(timeout=EXIT_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        proc.kill()
        out, err = proc.communicate()
        out += "\n<<TIMEOUT>>"
    if holder is not None:
        holder.close()

    record = {
        "name": scenario["name"],
        "argv": scenario["argv"],
        "signal": signalled,
        "hold_port": bool(scenario.get("hold_port")),
        "env": scenario.get("env", {}),
        "seed": scenario.get("seed", {}),
        "seed_dirs": scenario.get("seed_dirs", []),
        "probes": scenario.get("probes", []),
        "connect_host": host,
        "listening": listening,
        # The shell-visible code: a process killed by a signal reports
        # `128 + signum` to a shell, while `Popen.returncode` is `-signum`.
        # Recording the shell's number is what a script actually branches on.
        "exit_code": proc.returncode if proc.returncode >= 0 else 128 - proc.returncode,
        "stdout": mask(out, port, str(profile)),
        "stderr": mask(err, port, str(profile)),
        "bodies": bodies,
        "compare": scenario.get("compare", "full"),
    }
    shutil.rmtree(profile, ignore_errors=True)
    return record


#: The scenarios. Each is one process launch; together they cover both
#: commands' startup text, readiness line, served routes and exit codes.
SCENARIOS: list[dict] = [
    {
        "name": "dashboard_sigint",
        "argv": ["dashboard"],
        "signal": "SIGINT",
        # `/health` is the route the Rust engine serves byte-identically (the
        # analytics-backed reads are covered by `route_parity`/`analytics_parity`);
        # `/` is the static shell, whose HTML is a documented divergence.
        "probes": ["/health"],
    },
    {
        "name": "dashboard_sigterm",
        "argv": ["dashboard"],
        "signal": "SIGTERM",
        "probes": ["/health"],
    },
    {
        # A second run against an existing profile: no "Created default
        # config" line and no "token ready" line, because neither happened.
        "name": "dashboard_existing_profile",
        "argv": ["dashboard"],
        "signal": "SIGINT",
        "probes": ["/health"],
        "seed": {"config.yaml": "version: 3\n"},
    },
    {
        # The port is taken: uvicorn logs the bind error and exits 3.
        "name": "dashboard_port_taken",
        "argv": ["dashboard"],
        "hold_port": True,
        "probes": [],
    },
    {
        # 127.0.0.2 is not in `_LOOPBACK_HOSTS`, so this is the non-loopback
        # branch (the warning block) without exposing anything off-machine:
        # the address is still a loopback address at the OS level.
        "name": "dashboard_non_loopback_host",
        "argv": ["dashboard", "--host", "127.0.0.2"],
        "signal": "SIGINT",
        "connect_host": "127.0.0.2",
        "probes": ["/health"],
        "env": {"XPST_API_TOKEN": "capture-token"},
    },
    {
        "name": "ui_sigint",
        "argv": ["ui", "--no-browser"],
        "signal": "SIGINT",
        "probes": ["/health"],
    },
    {
        "name": "ui_json_sigint",
        "argv": ["ui", "--no-browser", "--json"],
        "signal": "SIGINT",
        "probes": ["/health"],
    },
    {
        "name": "ui_sigterm",
        "argv": ["ui", "--no-browser"],
        "signal": "SIGTERM",
        "probes": ["/health"],
    },
    {
        # A built UI: `ui_built: true`, no warning line, and `/` serves the
        # build's index rather than the placeholder.
        "name": "ui_with_build",
        "argv": ["ui", "--no-browser", "--json"],
        "signal": "SIGINT",
        "probes": ["/", "/health"],
        "seed": {"ui-dist/index.html": "<!doctype html><title>captured build</title>"},
        "env": {"XPST_UI_DIST": "<PROFILE>/ui-dist"},
    },
    {
        # `XPST_UI_DIST` set but empty is a MISS, not a fall-through: Python
        # returns None without looking at the packaged or checkout builds.
        "name": "ui_dist_override_empty",
        "argv": ["ui", "--no-browser", "--json"],
        "signal": "SIGINT",
        "probes": ["/health"],
        "seed_dirs": ["empty-dist"],
        "env": {"XPST_UI_DIST": "<PROFILE>/empty-dist"},
    },
]


def compare_scenarios(python: str, binary: str) -> int:
    """Run both engines over every scenario and report the first difference."""
    failures = 0
    for scenario in SCENARIOS:
        expected = run_scenario(scenario, [python, "-m", "xpst"], python)
        actual = run_scenario(scenario, [binary], None)
        problems: list[str] = []
        for field in ("listening", "exit_code"):
            if expected[field] != actual[field]:
                problems.append(f"{field}: python={expected[field]!r} rust={actual[field]!r}")
        for field in ("stdout", "stderr"):
            if expected[field] != actual[field]:
                problems.append(
                    f"{field} differs:\n--- python ---\n{expected[field]}\n--- rust ---\n{actual[field]}"
                )
        for want, got in zip(expected["bodies"], actual["bodies"]):
            if want["status"] != got["status"] or want["sha256"] != got["sha256"]:
                problems.append(
                    f"body {want['path']}: python={want['status']} rust={got['status']}\n"
                    f"  python: {want['body'][:200]}\n  rust:   {got['body'][:200]}"
                )
        if problems:
            failures += 1
            print(f"FAIL {scenario['name']}")
            for problem in problems:
                print("  " + problem.replace("\n", "\n  "))
        else:
            print(f"ok   {scenario['name']}")
    total = len(SCENARIOS)
    print(f"\n{total - failures} of {total} scenarios match")
    return 0 if failures == 0 else 1


def main() -> None:
    python = os.environ.get("XPST_PYTHON") or sys.executable
    if "--check-with" in sys.argv:
        index = sys.argv.index("--check-with")
        try:
            binary = str(Path(sys.argv[index + 1]).resolve())
        except IndexError:
            raise SystemExit("--check-with needs the path to the rust binary")
        raise SystemExit(compare_scenarios(python, binary))

    records = [run_scenario(scenario, [python, "-m", "xpst"], python) for scenario in SCENARIOS]
    if not records:
        raise SystemExit("refusing to write an empty fixture")
    document = {
        "schema_version": 1,
        "captured_from": "src/xpst/cli.py::dashboard / ::ui",
        "note": (
            "Produced by xtask/scripts/capture_server_launch.py: each scenario spawns the "
            "real Python command, waits for the port, probes the routes, sends the signal "
            "and records the exit code, stdout and stderr. Machine-specific values are "
            "masked (see the script's docstring)."
        ),
        "environment": PINNED_ENV,
        "scenario_count": len(records),
        "scenarios": records,
    }
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} ({len(records)} scenarios)")


if __name__ == "__main__":
    main()
