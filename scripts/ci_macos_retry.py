#!/usr/bin/env python3
"""Re-run a ``main`` CI run whose only red jobs are capacity-cancelled macOS legs.

Why this exists
---------------
GitHub's ``macos-latest`` pool is arm64 and capacity-constrained. A queued job
that never acquires a runner is cancelled by GitHub itself, and the run then
concludes ``failure`` even though every job that actually ran passed. Measured
on ``main`` (2026-12-01):

* run ``46655599369`` (``06f3e93``) -- 15 of 17 jobs green, ``macos-latest /
  Python 3.10`` and ``3.12`` cancelled with ``runner_name: ""`` and
  ``steps: []``. GitHub's own annotation: *"The job was not acquired by Runner
  of type hosted even after multiple attempts"*.
* run ``46609214408`` (``a9e0bd3``) -- the same shape, one leg.
* run ``46649134064`` (``fdae324``) -- 17/17 green, so the code was never the
  problem.

``gh run rerun <id> --failed`` recovers those runs, but a human has to notice
and type it. This script is the bounded, unattended version.

What it will and will not do
----------------------------
It re-runs a run only when **every** non-success job is a ``cancelled`` macOS
leg that never started. Anything else is left alone, because re-running a
genuine failure just burns a runner and hides the defect:

* a ``failure`` job anywhere in the run -> skip, and the reason names it;
* a ``cancelled`` job that is not a macOS leg -> skip (a human cancelled it, or
  a concurrency group killed it -- not a capacity event);
* a ``cancelled`` macOS leg that had acquired a runner or run a step -> skip
  (it was cancelled *after* starting, which is a different failure mode);
* a run that is not concluded ``failure`` -> skip.

The bound is GitHub's own ``run_attempt`` counter, not a file we keep
-------------------------------------------------------------------
``run_attempt`` is incremented server-side on every re-run, so "at most one
re-run per run id" is ``run_attempt < --max-attempts`` (default 2: attempt 1 is
the original, attempt 2 is our single re-run). That is tamper-proof in the way
a marker file is not -- there is no local state to lose, corrupt or replay, and
a re-run of a re-run is attempt 3 and therefore refused. Two further guards:

* a re-run flips the run's conclusion away from ``failure``, so the next tick
  does not even see it;
* the run is re-read (``GET /actions/runs/{id}``: attempt *and* conclusion)
  immediately before the re-run is issued, and re-classified. If another tick
  already re-ran it, ``run_attempt`` has moved and the budget refuses it; if it
  went green, the conclusion refuses it. A failed re-read skips the re-run
  rather than firing blind -- the run stays ``failure`` and the next tick
  classifies it again.

Serialisation is belt-and-braces. The workflow's ``concurrency`` group
(``ci-macos-capacity-retry``, ``cancel-in-progress: false``) keeps two ticks
from overlapping at all; the re-read above is the in-script guard that still
holds if someone removes that block.

Scope of one tick
-----------------
``--limit`` (default 20) bounds how many recent ``main`` runs are inspected, so
a capacity cancellation older than the last 20 runs is never revisited. With
``workflow_run`` firing on every CI completion that is fine in practice; a
backlog older than that needs a manual ``workflow_dispatch --limit N``.

Exit codes
----------
``0`` nothing to do or every decision was carried out, ``1`` a re-run was
attempted and failed, ``2`` usage error (bad repo slug, unreadable fixture).
A skipped run is a normal outcome, not an error.

Offline mode
------------
``--fixture PATH`` classifies a captured ``{run, jobs}`` payload instead of
calling the API, so the decision table is testable without a token or network.
``tests/fixtures/ci_macos_retry/`` holds real payloads from the runs above.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:  # pragma: no cover - typing only
    from collections.abc import Iterable, Sequence

# The job-name prefix the CI matrix gives its macOS legs. ``ci.yml`` names jobs
# ``${{ matrix.os }} / Python ${{ matrix.python-version }}``, so this is the
# same string the ruleset requires as a status context.
DEFAULT_MACOS_PREFIX = "macos-latest / "

# A run is re-run at most once: attempt 1 is the original, attempt 2 is ours.
DEFAULT_MAX_ATTEMPTS = 2

# Only these events are considered. A ``pull_request`` run is the PR's own
# gate and a re-run there is equally safe, but the card's scope is ``main``.
DEFAULT_EVENTS = ("push", "workflow_dispatch")

RERUN = "rerun"
SKIP = "skip"

# argparse's description; a module constant so the docstring is not sliced.
SUMMARY = "Re-run a main CI run whose only red jobs are capacity-cancelled macOS legs."


@dataclass(frozen=True)
class Verdict:
    """One run's decision, with the evidence that produced it."""

    run_id: int
    action: str
    reason: str
    cancelled_jobs: tuple[str, ...] = ()
    failed_jobs: tuple[str, ...] = ()
    run_attempt: int = 1

    @property
    def should_rerun(self) -> bool:
        return self.action == RERUN

    def to_dict(self) -> dict[str, object]:
        return {
            "run_id": self.run_id,
            "action": self.action,
            "reason": self.reason,
            "cancelled_jobs": list(self.cancelled_jobs),
            "failed_jobs": list(self.failed_jobs),
            "run_attempt": self.run_attempt,
        }


@dataclass(frozen=True)
class Job:
    """The subset of a job payload the decision needs."""

    name: str
    conclusion: str
    runner_name: str = ""
    steps: tuple[str, ...] = ()

    @property
    def never_started(self) -> bool:
        """True when the job was cancelled before it acquired a runner.

        GitHub reports a capacity cancellation as ``runner_name: ""`` and an
        empty ``steps`` list. A job cancelled *after* it started has both.
        """
        return not self.runner_name and not self.steps


@dataclass(frozen=True)
class Run:
    """The subset of a run payload the decision needs."""

    id: int
    conclusion: str
    event: str
    head_branch: str
    run_attempt: int = 1
    head_sha: str = ""


def parse_jobs(payload: Iterable[dict]) -> tuple[Job, ...]:
    """Build :class:`Job` values from a raw ``/jobs`` payload."""
    jobs: list[Job] = []
    for raw in payload:
        steps = tuple(str(step.get("name", "")) for step in (raw.get("steps") or []))
        jobs.append(
            Job(
                name=str(raw.get("name", "")),
                conclusion=str(raw.get("conclusion") or ""),
                runner_name=str(raw.get("runner_name") or ""),
                steps=steps,
            )
        )
    return tuple(jobs)


def parse_run(payload: dict) -> Run:
    """Build a :class:`Run` from a raw run payload."""
    return Run(
        id=int(payload["id"]),
        conclusion=str(payload.get("conclusion") or ""),
        event=str(payload.get("event") or ""),
        head_branch=str(payload.get("head_branch") or ""),
        run_attempt=int(payload.get("run_attempt") or 1),
        head_sha=str(payload.get("head_sha") or ""),
    )


def is_macos_leg(job: Job, prefix: str = DEFAULT_MACOS_PREFIX) -> bool:
    """True when the job is one of the matrix's macOS legs."""
    return job.name.startswith(prefix)


def classify(
    run: Run,
    jobs: Sequence[Job],
    *,
    max_attempts: int = DEFAULT_MAX_ATTEMPTS,
    macos_prefix: str = DEFAULT_MACOS_PREFIX,
    events: Sequence[str] = DEFAULT_EVENTS,
) -> Verdict:
    """Decide whether ``run`` is a capacity cancellation worth re-running.

    Pure: no network, no clock, no filesystem. Every branch is pinned by a test
    against a captured real payload.
    """
    cancelled = tuple(j.name for j in jobs if j.conclusion == "cancelled")
    failed = tuple(j.name for j in jobs if j.conclusion not in ("success", "cancelled", "skipped"))

    def skip(reason: str) -> Verdict:
        return Verdict(
            run_id=run.id,
            action=SKIP,
            reason=reason,
            cancelled_jobs=cancelled,
            failed_jobs=failed,
            run_attempt=run.run_attempt,
        )

    if run.conclusion != "failure":
        return skip(f"conclusion is {run.conclusion or 'unfinished'}, not failure")
    if run.event not in events:
        return skip(f"event {run.event!r} is out of scope")
    if run.run_attempt >= max_attempts:
        return skip(f"attempt budget spent ({run.run_attempt} of {max_attempts})")

    # A genuine failure is never re-run: that is the whole point of the guard.
    if failed:
        return skip(f"genuine failure in {len(failed)} job(s): {', '.join(failed)}")

    if not cancelled:
        return skip("no cancelled job and no failed job -- nothing to recover")

    non_macos = tuple(name for name in cancelled if not name.startswith(macos_prefix))
    if non_macos:
        return skip(f"cancelled job(s) outside the macOS matrix: {', '.join(non_macos)}")

    started = tuple(j.name for j in jobs if j.conclusion == "cancelled" and not j.never_started)
    if started:
        return skip(f"cancelled after starting (not a capacity event): {', '.join(started)}")

    return Verdict(
        run_id=run.id,
        action=RERUN,
        reason=f"{len(cancelled)} macOS leg(s) cancelled before acquiring a runner",
        cancelled_jobs=cancelled,
        failed_jobs=failed,
        run_attempt=run.run_attempt,
    )


# --- GitHub plumbing -------------------------------------------------------


def _gh(*args: str) -> str:
    """Run ``gh`` and return stdout, raising on a non-zero exit."""
    completed = subprocess.run(["gh", *args], capture_output=True, text=True, check=False)
    if completed.returncode != 0:
        raise RuntimeError(f"gh {' '.join(args)} failed: {completed.stderr.strip()}")
    return completed.stdout


def list_failed_runs(repo: str, branch: str, workflow: str, limit: int) -> list[Run]:
    """Recent concluded-``failure`` runs on ``branch`` for ``workflow``.

    The branch is filtered **client-side**, not with ``gh run list --branch``.
    GitHub's server-side branch filter is an index that lags: measured
    2026-12-02, ``--branch main --workflow ci.yml`` still answered ``ccaab42``
    as the newest main run 1h20m after ``c9ec0fe`` had concluded ``failure``,
    while the same query without ``--branch`` returned ``c9ec0fe`` first. A
    capacity-cancelled run is exactly the one that needs re-running, so a stale
    index means the lane silently never sees it -- the failure mode this
    function exists to prevent. Fetch unfiltered and filter here.
    """
    raw = _gh(
        "run",
        "list",
        "--repo",
        repo,
        "--workflow",
        workflow,
        "--limit",
        str(limit),
        "--json",
        "databaseId,conclusion,event,headBranch,headSha,attempt",
    )
    runs: list[Run] = []
    for entry in json.loads(raw):
        if entry.get("conclusion") != "failure":
            continue
        if str(entry.get("headBranch") or "") != branch:
            continue
        runs.append(
            Run(
                id=int(entry["databaseId"]),
                conclusion=str(entry.get("conclusion") or ""),
                event=str(entry.get("event") or ""),
                head_branch=str(entry.get("headBranch") or ""),
                run_attempt=int(entry.get("attempt") or 1),
                head_sha=str(entry.get("headSha") or ""),
            )
        )
    return runs


def fetch_jobs(repo: str, run: Run) -> tuple[Job, ...]:
    """Jobs of the run's *current* attempt."""
    raw = _gh(
        "api",
        f"repos/{repo}/actions/runs/{run.id}/attempts/{run.run_attempt}/jobs",
        "--paginate",
    )
    # ``--paginate`` concatenates JSON objects; merge their ``jobs`` arrays.
    jobs: list[dict] = []
    decoder = json.JSONDecoder()
    text = raw.strip()
    index = 0
    while index < len(text):
        obj, index = decoder.raw_decode(text, index)
        jobs.extend(obj.get("jobs") or [])
        while index < len(text) and text[index] in " \t\r\n":
            index += 1
    return parse_jobs(jobs)


def reread_run(repo: str, run_id: int) -> Run:
    """The run's *current* state -- attempt and conclusion -- read fresh.

    Called immediately before a re-run is issued. If another tick already
    re-ran the run, ``run_attempt`` has moved and the re-classification refuses
    it on the attempt budget instead of firing a second re-run.
    """
    raw = _gh("api", f"repos/{repo}/actions/runs/{run_id}")
    return parse_run(json.loads(raw))


def rerun_failed(repo: str, run_id: int) -> None:
    """``gh run rerun <id> --failed`` -- re-queues only the non-success jobs."""
    _gh("run", "rerun", str(run_id), "--repo", repo, "--failed")


# --- Entry point -----------------------------------------------------------


def _load_fixture(path: Path) -> tuple[Run, tuple[Job, ...]]:
    payload = json.loads(path.read_text(encoding="utf-8"))
    return parse_run(payload["run"]), parse_jobs(payload["jobs"])


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=SUMMARY)
    parser.add_argument("--repo", default="TysAIs/xPST", help="owner/name (default: %(default)s)")
    parser.add_argument("--branch", default="main", help="branch to watch (default: %(default)s)")
    parser.add_argument("--workflow", default="ci.yml", help="workflow file (default: %(default)s)")
    parser.add_argument("--limit", type=int, default=20, help="how many recent runs to inspect")
    parser.add_argument(
        "--max-attempts",
        type=int,
        default=DEFAULT_MAX_ATTEMPTS,
        help="re-run only while run_attempt is below this (default: %(default)s = one re-run)",
    )
    parser.add_argument("--macos-prefix", default=DEFAULT_MACOS_PREFIX)
    parser.add_argument(
        "--fixture",
        action="append",
        default=[],
        metavar="PATH",
        help="classify a captured {run, jobs} payload instead of calling the API (repeatable)",
    )
    parser.add_argument("--dry-run", action="store_true", help="decide, print, do not re-run")
    parser.add_argument("--json", action="store_true", help="machine-readable output")
    args = parser.parse_args(argv)

    if "/" not in args.repo:
        print(f"::error::--repo must be owner/name, got {args.repo!r}", file=sys.stderr)
        return 2

    verdicts: list[Verdict] = []
    failures = 0

    if args.fixture:
        for raw_path in args.fixture:
            path = Path(raw_path)
            try:
                run, jobs = _load_fixture(path)
            except (OSError, KeyError, ValueError) as exc:
                print(f"::error::cannot read fixture {path}: {exc}", file=sys.stderr)
                return 2
            verdicts.append(classify(run, jobs, max_attempts=args.max_attempts, macos_prefix=args.macos_prefix))
    else:
        try:
            runs = list_failed_runs(args.repo, args.branch, args.workflow, args.limit)
        except RuntimeError as exc:
            print(f"::error::{exc}", file=sys.stderr)
            return 1
        for run in runs:
            try:
                jobs = fetch_jobs(args.repo, run)
            except RuntimeError as exc:
                print(f"::warning::could not read jobs for run {run.id}: {exc}", file=sys.stderr)
                continue
            verdict = classify(run, jobs, max_attempts=args.max_attempts, macos_prefix=args.macos_prefix)
            verdicts.append(verdict)
            if not verdict.should_rerun or args.dry_run:
                continue
            # Re-read the run immediately before firing: another tick may have
            # re-run it (attempt moved) or it may have gone green. Re-classify
            # on the fresh state so the bound is enforced against what the API
            # says *now*, not against the list we read minutes ago.
            try:
                fresh = reread_run(args.repo, run.id)
            except RuntimeError as exc:
                print(
                    f"::warning:: could not re-read run {run.id} before re-running it: {exc}",
                    file=sys.stderr,
                )
                verdicts[-1] = Verdict(
                    run_id=run.id,
                    action=SKIP,
                    reason=f"re-read before re-run failed: {exc}",
                    cancelled_jobs=verdict.cancelled_jobs,
                    failed_jobs=verdict.failed_jobs,
                    run_attempt=verdict.run_attempt,
                )
                continue
            fresh_verdict = classify(fresh, jobs, max_attempts=args.max_attempts, macos_prefix=args.macos_prefix)
            verdicts[-1] = fresh_verdict
            if not fresh_verdict.should_rerun:
                print(
                    f"skipped {run.id} on re-read: {fresh_verdict.reason}",
                    file=sys.stderr,
                )
                continue
            try:
                rerun_failed(args.repo, run.id)
            except RuntimeError as exc:
                print(f"::error::re-run of {run.id} failed: {exc}", file=sys.stderr)
                failures += 1
                continue
            print(f"re-ran {run.id} (attempt {fresh.run_attempt} -> {fresh.run_attempt + 1})")

    if args.json:
        print(json.dumps([v.to_dict() for v in verdicts], indent=2, sort_keys=True))
    else:
        for verdict in verdicts:
            print(f"run {verdict.run_id}: {verdict.action.upper()} -- {verdict.reason}")
        reruns = sum(1 for v in verdicts if v.should_rerun)
        print(f"{len(verdicts)} run(s) inspected, {reruns} eligible for a re-run")

    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
