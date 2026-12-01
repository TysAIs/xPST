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

#: Ports a scenario names itself (an out-of-range `--port`, or one supplied by
#: `XPST_DASHBOARD_PORT`). They are part of the scenario, not of the machine, so
#: they mask to the same `:PORT` placeholder the harness's own port does.
NAMED_PORTS = (70000, 65536, 18099)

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


def wait_for_ready_line(proc: subprocess.Popen, deadline: float) -> str:
    """Read stdout until the readiness line arrives; return it.

    The line is consumed from the pipe, so the caller prepends it to the rest of
    stdout. A process that exits first returns whatever it wrote.
    """
    while time.monotonic() < deadline:
        line = proc.stdout.readline()
        if not line:
            return ""
        if line.lstrip().startswith("{"):
            return line
    return ""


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


def contract_stderr(text: str) -> str:
    """Collapse a Python traceback to the exception line it ends with.

    A traceback's frames name `asyncio`, `uvicorn` and the interpreter's own
    install path — a property of the Python installation, not of the engine, and
    a compiled engine has no equivalent of them. The contract is the exception
    line (what a script greps for) plus everything logged before it, so a
    scenario that expects a traceback compares those and records the frames as
    the ledger's named deviation.
    """
    lines = text.split("\n")
    start = next(
        (index for index, line in enumerate(lines) if line.startswith("ERROR:    Traceback")),
        None,
    )
    if start is None:
        return text
    # The exception line is the last non-empty line of the traceback; the
    # frames between the `ERROR:` header and it are the deviation.
    end = max(
        (index for index, line in enumerate(lines[start:], start) if line.strip()),
        default=start,
    )
    collapsed = lines[:start] + [lines[end]] + lines[end + 1 :]
    return "\n".join(collapsed)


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
    # A port the scenario asked for by name (an out-of-range one, or one the
    # env var supplied) is a property of the scenario, not of the machine, so
    # it is masked to the same placeholder the harness port uses.
    for named in NAMED_PORTS:
        text = text.replace(f":{named}", ":PORT")
        text = text.replace(f"', {named})", "', PORT)")
    # A usage error names the program: Click prints `python -m xpst` because the
    # harness runs the engine as a module, the Rust binary prints `xpst`. That
    # is the ledger's recorded usage-error deviation, so both mask to `xpst`.
    text = text.replace("python -m xpst", "xpst")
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

    # `port_arg` pins the value the command is given (an out-of-range port, or
    # 0 for an ephemeral bind); `omit_port` leaves the flag off entirely so the
    # declared `envvar`/default decides; otherwise the harness picks a free one.
    port_arg = scenario.get("port_arg")
    argv = list(argv_prefix) + list(scenario["argv"])
    if not scenario.get("omit_port"):
        argv += ["--port", str(port if port_arg is None else port_arg)]

    # A scenario that relies on a fixed port (the declared default) refuses to
    # run when something else already holds it, rather than recording a bind
    # failure and calling it parity.
    required = scenario.get("require_free_port")
    if required is not None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe_sock:
            probe_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                probe_sock.bind(("127.0.0.1", required))
            except OSError as error:
                raise SystemExit(
                    f"scenario {scenario['name']} needs port {required} free: {error}"
                )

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
    # The port to probe: the harness's own, unless the scenario names one.
    connect_port = scenario.get("connect_port", port)
    # How to decide the command has reached the state the scenario is about:
    # `port` waits for the socket, `exit` waits for the process to fail on its
    # own (a bind refusal), `ready` waits for the readiness line on stdout (an
    # ephemeral bind, whose port is only known from that line).
    #
    # `ready` reads the pipe rather than sleeping: a fixed sleep is a race on a
    # slow runner, and losing it signals the engine mid-startup, which records
    # Click's interrupt path instead of the readiness line.
    wait_mode = scenario.get("wait_mode", "port")
    ready_line = ""
    if wait_mode == "port":
        listening = wait_for_port(host, connect_port, proc)
    else:
        listening = False
        deadline = time.monotonic() + LISTEN_TIMEOUT_S
        if wait_mode == "exit":
            while time.monotonic() < deadline and proc.poll() is None:
                time.sleep(0.05)
        else:
            ready_line = wait_for_ready_line(proc, deadline)
    bodies = [probe(host, connect_port, path) for path in scenario.get("probes", [])]
    # Give the access log a moment to flush before the signal. A scenario that
    # signals *on accept* skips it: the point of `settle_ms: 0` is to send the
    # signal in the same instant the socket starts accepting, which is the
    # window a handler installed after the bind would miss.
    settle = scenario.get("settle_ms", 300) / 1000.0
    if settle:
        time.sleep(settle)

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
    # The line consumed while waiting is the first line of stdout.
    out = ready_line + out

    record = {
        "name": scenario["name"],
        "argv": scenario["argv"],
        "signal": signalled,
        "hold_port": bool(scenario.get("hold_port")),
        "port_arg": port_arg,
        "omit_port": bool(scenario.get("omit_port")),
        "connect_port": scenario.get("connect_port"),
        "require_free_port": scenario.get("require_free_port"),
        "wait_mode": scenario.get("wait_mode", "port"),
        "settle_ms": scenario.get("settle_ms", 300),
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
        # A scenario that expects a traceback compares the exception line, not
        # the frames (see `contract_stderr`).
        "stderr": mask(
            contract_stderr(err) if scenario.get("traceback") else err,
            port,
            str(profile),
        ),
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
        "wait_mode": "exit",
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
    {
        # A port outside `u16` is not a usage error: Click's `int` accepts it,
        # the banner prints the requested value, and the bind raises
        # `OverflowError` — exit 1, no shutdown block, no readiness line.
        "name": "dashboard_port_out_of_range",
        "argv": ["dashboard"],
        "port_arg": 70000,
        "wait_mode": "exit",
        "traceback": True,
        "probes": [],
    },
    {
        # `ui` prints nothing on stdout in either mode when the port cannot be
        # bound, and must not print a readiness line for a port nobody asked
        # for (the defect this scenario exists to catch).
        "name": "ui_port_out_of_range",
        "argv": ["ui", "--no-browser"],
        "port_arg": 70000,
        "wait_mode": "exit",
        "traceback": True,
        "probes": [],
    },
    {
        # `--port 0` is a real request for an ephemeral port: the banner says
        # `:0`, the server binds one the OS picks, and the readiness line names
        # the port it actually got.
        "name": "ui_port_zero",
        "argv": ["ui", "--no-browser", "--json"],
        "port_arg": 0,
        "wait_mode": "ready",
        "probes": [],
    },
    {
        # `dashboard --port` declares `envvar="XPST_DASHBOARD_PORT"`: with no
        # flag, the variable supplies the port.
        "name": "dashboard_env_port",
        "argv": ["dashboard"],
        "omit_port": True,
        "require_free_port": 18099,
        "connect_port": 18099,
        "probes": ["/health"],
        "env": {"XPST_DASHBOARD_PORT": "18099"},
    },
    {
        # A non-integer in the variable is Click's exit-2 usage error, with the
        # same message `--port abc` produces.
        "name": "dashboard_env_port_invalid",
        "argv": ["dashboard"],
        "omit_port": True,
        "wait_mode": "exit",
        "probes": [],
        "env": {"XPST_DASHBOARD_PORT": "abc"},
    },
    {
        # An empty variable is unset: the declared default (8080) applies. No
        # flag is passed (`omit_port`), so the banner must say 8080 — the
        # declared default, not the harness's free port.
        "name": "dashboard_env_port_empty",
        "argv": ["dashboard"],
        "omit_port": True,
        "require_free_port": 8080,
        "connect_port": 8080,
        "probes": ["/health"],
        "env": {"XPST_DASHBOARD_PORT": ""},
    },
    {
        # An explicit `--port` wins over the variable: the variable names an
        # out-of-range port, and the flag's free port is what binds and serves.
        "name": "dashboard_env_port_overridden",
        "argv": ["dashboard"],
        "probes": ["/health"],
        "env": {"XPST_DASHBOARD_PORT": "70000"},
    },
    {
        # The variable alone, with no flag, supplies an out-of-range port: the
        # same `OverflowError` path as `--port 70000`, which is what proves the
        # variable is read at all rather than silently ignored.
        "name": "dashboard_env_port_out_of_range",
        "argv": ["dashboard"],
        "omit_port": True,
        "wait_mode": "exit",
        "traceback": True,
        "probes": [],
        "env": {"XPST_DASHBOARD_PORT": "70000"},
    },
    {
        # SIGINT in the same instant the socket starts accepting, with no probe
        # in between. Python installs uvicorn's handlers before it binds, so
        # "the port accepts" is a hard readiness signal there; an engine that
        # installs its handlers after the bind is already accepting dies of the
        # default disposition (exit 130, no shutdown block) instead of draining.
        # `settle_ms: 0` and `probes: []` are what make this the window.
        "name": "dashboard_sigint_on_accept",
        "argv": ["dashboard"],
        "signal": "SIGINT",
        "settle_ms": 0,
        "probes": [],
    },
    {
        # The same for `ui`: Python exits 1 with Click's `Aborted!` and the full
        # shutdown block, so a signal on accept must not be a bare 130.
        "name": "ui_sigint_on_accept",
        "argv": ["ui", "--no-browser"],
        "signal": "SIGINT",
        "settle_ms": 0,
        "probes": [],
    },
    {
        # And SIGTERM on accept: Python re-raises it after the shutdown block,
        # so the shell sees 143 *and* the block; a default-disposition death
        # writes nothing.
        "name": "dashboard_sigterm_on_accept",
        "argv": ["dashboard"],
        "signal": "SIGTERM",
        "settle_ms": 0,
        "probes": [],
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
