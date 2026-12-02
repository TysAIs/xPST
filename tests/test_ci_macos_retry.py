"""The macOS capacity-retry lane must fire on a capacity cancellation and never on a real failure.

GitHub's ``macos-latest`` pool is arm64 and capacity-constrained: a queued job
that never acquires a runner is cancelled by GitHub itself, and the run then
concludes ``failure`` with every job that actually ran green. Measured on
``main`` (2026-12-01): run ``46655599369`` was 15/17 green with two macOS legs
cancelled at ``runner_name: ""`` / ``steps: []``, run ``46609214408`` had the
same shape on one leg, and run ``46649134064`` was 17/17 green.

``scripts/ci_macos_retry.py`` re-runs such a run once. The dangerous direction
is the other one -- re-running a genuine failure burns a runner and hides the
defect -- so both directions are pinned here against payloads captured from
those real runs (``tests/fixtures/ci_macos_retry/``), not hand-written shapes.

The bound is GitHub's own ``run_attempt`` counter rather than a marker file, so
"at most one re-run per run id" is proven by feeding attempt 2 and attempt 3.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "ci_macos_retry.py"
WORKFLOW = ROOT / ".github" / "workflows" / "ci-macos-retry.yml"
FIXTURES = ROOT / "tests" / "fixtures" / "ci_macos_retry"

sys.path.insert(0, str(ROOT / "scripts"))

import ci_macos_retry as retry  # noqa: E402  (path set above)


def _load(slug: str) -> tuple[retry.Run, tuple[retry.Job, ...]]:
    payload = json.loads((FIXTURES / f"{slug}.json").read_text(encoding="utf-8"))
    return retry.parse_run(payload["run"]), retry.parse_jobs(payload["jobs"])


def _verdict(slug: str, **kwargs) -> retry.Verdict:
    run, jobs = _load(slug)
    return retry.classify(run, jobs, **kwargs)


# --- The decision table, against captured real payloads --------------------


def test_one_capacity_cancelled_macos_leg_is_re_run() -> None:
    """Run 46609214408: 16 green, `macos-latest / Python 3.11` cancelled, no runner."""
    verdict = _verdict("capacity-cancelled-one-macos-leg")
    assert verdict.should_rerun, verdict.reason
    assert verdict.cancelled_jobs == ("macos-latest / Python 3.11",)
    assert verdict.failed_jobs == ()


def test_two_capacity_cancelled_macos_legs_are_re_run() -> None:
    """Run 46655599369 attempt 1: 15 green, `3.10` and `3.12` cancelled."""
    verdict = _verdict("capacity-cancelled-two-macos-legs")
    assert verdict.should_rerun, verdict.reason
    assert verdict.cancelled_jobs == ("macos-latest / Python 3.10", "macos-latest / Python 3.12")


def test_a_genuine_macos_failure_is_never_re_run() -> None:
    """Run 46553402107: `macos-latest / Python 3.13` failed after 19 steps."""
    verdict = _verdict("genuine-macos-failure")
    assert not verdict.should_rerun
    assert verdict.failed_jobs == ("macos-latest / Python 3.13",)
    assert "genuine failure" in verdict.reason


def test_a_genuine_windows_failure_is_never_re_run() -> None:
    verdict = _verdict("genuine-windows-failure")
    assert not verdict.should_rerun
    assert verdict.failed_jobs == ("windows-latest / Python 3.13",)


def test_four_genuine_windows_failures_are_never_re_run() -> None:
    """Run 45688432461: the choco-ffmpeg incident, four windows legs red."""
    verdict = _verdict("genuine-four-windows-failures")
    assert not verdict.should_rerun
    assert len(verdict.failed_jobs) == 4


def test_non_matrix_failures_are_never_re_run() -> None:
    """Run 45199424552: `Licence policy` and `Rust engine (P0 scaffold)` failed."""
    verdict = _verdict("genuine-licence-and-rust-failures")
    assert not verdict.should_rerun
    assert set(verdict.failed_jobs) == {"Licence policy", "Rust engine (P0 scaffold)"}


def test_an_all_green_run_is_left_alone() -> None:
    verdict = _verdict("all-green")
    assert not verdict.should_rerun
    assert "not failure" in verdict.reason


# --- The bound: one re-run per run id --------------------------------------


@pytest.mark.parametrize("attempt", [2, 3, 7])
def test_a_run_already_re_run_is_not_re_run_again(attempt: int) -> None:
    """`run_attempt` is GitHub's own counter, so the bound survives a lost marker file."""
    run, jobs = _load("capacity-cancelled-two-macos-legs")
    spent = retry.Run(
        id=run.id,
        conclusion=run.conclusion,
        event=run.event,
        head_branch=run.head_branch,
        run_attempt=attempt,
        head_sha=run.head_sha,
    )
    verdict = retry.classify(spent, jobs)
    assert not verdict.should_rerun
    assert "attempt budget spent" in verdict.reason


def test_the_attempt_budget_is_configurable_but_defaults_to_one_re_run() -> None:
    assert retry.DEFAULT_MAX_ATTEMPTS == 2
    run, jobs = _load("capacity-cancelled-one-macos-leg")
    assert retry.classify(run, jobs, max_attempts=1).should_rerun is False
    assert retry.classify(run, jobs, max_attempts=2).should_rerun is True


# --- Shapes that look like a capacity cancellation but are not -------------


def _job(name: str, conclusion: str, runner: str = "", steps: tuple[str, ...] = ()) -> retry.Job:
    return retry.Job(name=name, conclusion=conclusion, runner_name=runner, steps=steps)


def _run(conclusion: str = "failure", event: str = "push", attempt: int = 1) -> retry.Run:
    return retry.Run(id=1, conclusion=conclusion, event=event, head_branch="main", run_attempt=attempt)


def test_a_macos_leg_cancelled_after_it_started_is_not_a_capacity_event() -> None:
    """A job that acquired a runner and ran steps was cancelled for another reason."""
    jobs = (
        _job("ubuntu-latest / Python 3.13", "success"),
        _job("macos-latest / Python 3.13", "cancelled", runner="GitHub Actions 1000029410", steps=("Checkout",)),
    )
    verdict = retry.classify(_run(), jobs)
    assert not verdict.should_rerun
    assert "cancelled after starting" in verdict.reason


def test_a_cancelled_non_macos_job_is_not_a_capacity_event() -> None:
    jobs = (
        _job("ubuntu-latest / Python 3.13", "success"),
        _job("windows-latest / Python 3.13", "cancelled"),
    )
    verdict = retry.classify(_run(), jobs)
    assert not verdict.should_rerun
    assert "outside the macOS matrix" in verdict.reason


def test_a_capacity_cancellation_alongside_a_genuine_failure_is_not_re_run() -> None:
    """The mixed shape is the one that would hide a defect, so it must lose."""
    jobs = (
        _job("macos-latest / Python 3.10", "cancelled"),
        _job("macos-latest / Python 3.13", "failure", runner="GitHub Actions 1", steps=("Test",)),
    )
    verdict = retry.classify(_run(), jobs)
    assert not verdict.should_rerun
    assert verdict.failed_jobs == ("macos-latest / Python 3.13",)


def test_skipped_jobs_are_not_failures() -> None:
    """`skipped` is a normal matrix outcome (a conditional step), not a red job."""
    jobs = (
        _job("macos-latest / Python 3.10", "cancelled"),
        _job("ubuntu-latest / Python 3.10", "skipped"),
    )
    assert retry.classify(_run(), jobs).should_rerun


def test_a_pull_request_run_is_out_of_scope_by_default() -> None:
    jobs = (_job("macos-latest / Python 3.10", "cancelled"),)
    verdict = retry.classify(_run(event="pull_request"), jobs)
    assert not verdict.should_rerun
    assert "out of scope" in verdict.reason


def test_a_run_with_no_red_job_is_not_re_run() -> None:
    """Defensive: a `failure` conclusion with nothing red is not a capacity event."""
    jobs = (_job("ubuntu-latest / Python 3.13", "success"),)
    verdict = retry.classify(_run(), jobs)
    assert not verdict.should_rerun
    assert "nothing to recover" in verdict.reason


# --- The CLI: it must not call `gh run rerun` for a genuine failure --------


def test_cli_reruns_a_capacity_cancellation_and_nothing_else(monkeypatch, capsys) -> None:
    """Drive `main()` in live mode with the API stubbed; record every re-run."""
    capacity = _load("capacity-cancelled-one-macos-leg")
    genuine = _load("genuine-macos-failure")
    runs = [capacity[0], genuine[0]]
    jobs_by_id = {capacity[0].id: capacity[1], genuine[0].id: genuine[1]}
    rerun_calls: list[int] = []

    monkeypatch.setattr(retry, "list_failed_runs", lambda *a, **k: runs)
    monkeypatch.setattr(retry, "fetch_jobs", lambda repo, run: jobs_by_id[run.id])
    monkeypatch.setattr(retry, "reread_run", lambda repo, run_id: capacity[0])
    monkeypatch.setattr(retry, "rerun_failed", lambda repo, run_id: rerun_calls.append(run_id))

    assert retry.main(["--repo", "owner/name"]) == 0
    assert rerun_calls == [capacity[0].id], "only the capacity-cancelled run may be re-run"
    out = capsys.readouterr().out
    assert f"re-ran {capacity[0].id}" in out


# --- The run list: the branch filter must not be server-side --------------
# GitHub's `--branch` filter is a lagging index. Measured 2026-12-02: the newest
# main run (`c9ec0fe`, concluded `failure`) was still missing from
# `gh run list --branch main --workflow ci.yml` 1h20m after it concluded, while
# the same query without `--branch` returned it first. A capacity-cancelled run
# is exactly the one this lane must re-run, so a stale index makes the lane
# silently do nothing -- the failure it exists to prevent.


def test_list_failed_runs_filters_the_branch_client_side(monkeypatch) -> None:
    """The newest main run must be found even when the server index omits it.

    The stub answers the way GitHub did: the unfiltered list carries the newest
    main run, and a server-side `--branch` filter would have dropped it. The
    script must not pass `--branch` at all, and must still return only main.
    """
    calls: list[tuple[str, ...]] = []
    payload = [
        {
            "databaseId": 3,
            "conclusion": "failure",
            "event": "push",
            "headBranch": "main",
            "headSha": "c" * 40,
            "attempt": 1,
        },
        {
            "databaseId": 2,
            "conclusion": "failure",
            "event": "push",
            "headBranch": "feature",
            "headSha": "b" * 40,
            "attempt": 1,
        },
        {
            "databaseId": 1,
            "conclusion": "success",
            "event": "push",
            "headBranch": "main",
            "headSha": "a" * 40,
            "attempt": 1,
        },
    ]

    def fake_gh(*args: str) -> str:
        calls.append(args)
        return json.dumps(payload)

    monkeypatch.setattr(retry, "_gh", fake_gh)

    runs = retry.list_failed_runs("owner/name", "main", "ci.yml", 20)

    assert [run.id for run in runs] == [3], "only the failed main run is eligible"
    assert calls, "the script must call gh"
    assert "--branch" not in calls[0], "a server-side --branch filter lags and hides the newest run; filter client-side"
    assert "--workflow" in calls[0]


def test_list_failed_runs_keeps_the_limit_on_the_unfiltered_query(monkeypatch) -> None:
    """Dropping `--branch` must not drop the bound: `--limit` still applies."""
    calls: list[tuple[str, ...]] = []
    monkeypatch.setattr(retry, "_gh", lambda *a: calls.append(a) or "[]")

    retry.list_failed_runs("owner/name", "main", "ci.yml", 7)

    assert "--limit" in calls[0]
    assert calls[0][calls[0].index("--limit") + 1] == "7"


# --- The re-read: the in-script guard against a second tick ----------------
#
# The workflow's `concurrency` group serialises ticks, but the script must not
# depend on it: the docstring promises the run is re-read and re-classified
# immediately before the re-run is issued. These pin that promise.


def _instrument(monkeypatch, runs, jobs_by_id, fresh_by_id, rerun_calls) -> list[str]:
    """Stub the API and record the order of the calls the script makes."""
    order: list[str] = []

    def list_runs(*a, **k):
        order.append("list")
        return runs

    def fetch(repo, run):
        order.append(f"jobs:{run.id}")
        return jobs_by_id[run.id]

    def reread(repo, run_id):
        order.append(f"reread:{run_id}")
        return fresh_by_id[run_id]

    def rerun(repo, run_id):
        order.append(f"rerun:{run_id}")
        rerun_calls.append(run_id)

    monkeypatch.setattr(retry, "list_failed_runs", list_runs)
    monkeypatch.setattr(retry, "fetch_jobs", fetch)
    monkeypatch.setattr(retry, "reread_run", reread)
    monkeypatch.setattr(retry, "rerun_failed", rerun)
    return order


def test_the_run_is_re_read_immediately_before_the_re_run(monkeypatch) -> None:
    """The re-read must sit between the classification and the re-run, not before it."""
    capacity = _load("capacity-cancelled-one-macos-leg")
    rerun_calls: list[int] = []
    order = _instrument(
        monkeypatch,
        [capacity[0]],
        {capacity[0].id: capacity[1]},
        {capacity[0].id: capacity[0]},
        rerun_calls,
    )

    assert retry.main(["--repo", "owner/name"]) == 0
    assert rerun_calls == [capacity[0].id]
    assert order == ["list", f"jobs:{capacity[0].id}", f"reread:{capacity[0].id}", f"rerun:{capacity[0].id}"]


def test_a_run_another_tick_already_re_ran_is_not_re_run_again(monkeypatch, capsys) -> None:
    """The list said attempt 1; the fresh read says attempt 2 -- the budget refuses it."""
    capacity = _load("capacity-cancelled-one-macos-leg")
    stale = capacity[0]
    fresh = retry.Run(
        id=stale.id,
        conclusion=stale.conclusion,
        event=stale.event,
        head_branch=stale.head_branch,
        run_attempt=2,
        head_sha=stale.head_sha,
    )
    rerun_calls: list[int] = []
    _instrument(monkeypatch, [stale], {stale.id: capacity[1]}, {stale.id: fresh}, rerun_calls)

    assert retry.main(["--repo", "owner/name"]) == 0
    assert rerun_calls == [], "a second tick must not fire on an attempt that already moved"
    captured = capsys.readouterr()
    assert "skipped" in captured.err and "attempt budget spent (2 of 2)" in captured.err
    # The verdict must report the fresh attempt, not the stale one from the list.
    assert "SKIP -- attempt budget spent (2 of 2)" in captured.out


def test_a_run_that_went_green_between_the_list_and_the_re_run_is_not_re_run(monkeypatch, capsys) -> None:
    capacity = _load("capacity-cancelled-one-macos-leg")
    stale = capacity[0]
    fresh = retry.Run(
        id=stale.id,
        conclusion="success",
        event=stale.event,
        head_branch=stale.head_branch,
        run_attempt=stale.run_attempt,
        head_sha=stale.head_sha,
    )
    rerun_calls: list[int] = []
    _instrument(monkeypatch, [stale], {stale.id: capacity[1]}, {stale.id: fresh}, rerun_calls)

    assert retry.main(["--repo", "owner/name"]) == 0
    assert rerun_calls == []
    assert "conclusion is success" in capsys.readouterr().err


def test_a_failed_re_read_skips_the_re_run_instead_of_firing_blind(monkeypatch, capsys) -> None:
    """If the API cannot be read, do nothing: the run stays red and the next tick retries."""
    capacity = _load("capacity-cancelled-one-macos-leg")
    rerun_calls: list[int] = []
    monkeypatch.setattr(retry, "list_failed_runs", lambda *a, **k: [capacity[0]])
    monkeypatch.setattr(retry, "fetch_jobs", lambda repo, run: capacity[1])

    def boom(repo: str, run_id: int) -> retry.Run:
        raise RuntimeError("gh api repos/owner/name/actions/runs/1 failed: HTTP 502")

    monkeypatch.setattr(retry, "reread_run", boom)
    monkeypatch.setattr(retry, "rerun_failed", lambda repo, run_id: rerun_calls.append(run_id))

    assert retry.main(["--repo", "owner/name"]) == 0
    assert rerun_calls == []
    captured = capsys.readouterr()
    assert "could not re-read run" in captured.err
    assert "re-read before re-run failed" in captured.out


def test_dry_run_does_not_re_read(monkeypatch) -> None:
    """`--dry-run` classifies only; it must not spend an API call on a re-read."""
    capacity = _load("capacity-cancelled-one-macos-leg")
    rerun_calls: list[int] = []
    order = _instrument(
        monkeypatch,
        [capacity[0]],
        {capacity[0].id: capacity[1]},
        {capacity[0].id: capacity[0]},
        rerun_calls,
    )

    assert retry.main(["--repo", "owner/name", "--dry-run"]) == 0
    assert rerun_calls == []
    assert order == ["list", f"jobs:{capacity[0].id}"]


def test_cli_dry_run_never_calls_gh(monkeypatch) -> None:
    capacity = _load("capacity-cancelled-one-macos-leg")
    rerun_calls: list[int] = []
    monkeypatch.setattr(retry, "list_failed_runs", lambda *a, **k: [capacity[0]])
    monkeypatch.setattr(retry, "fetch_jobs", lambda repo, run: capacity[1])
    monkeypatch.setattr(retry, "rerun_failed", lambda repo, run_id: rerun_calls.append(run_id))

    assert retry.main(["--repo", "owner/name", "--dry-run"]) == 0
    assert rerun_calls == []


def test_cli_reports_a_failed_rerun_as_an_error(monkeypatch) -> None:
    capacity = _load("capacity-cancelled-one-macos-leg")
    monkeypatch.setattr(retry, "list_failed_runs", lambda *a, **k: [capacity[0]])
    monkeypatch.setattr(retry, "fetch_jobs", lambda repo, run: capacity[1])
    monkeypatch.setattr(retry, "reread_run", lambda repo, run_id: capacity[0])

    def boom(repo: str, run_id: int) -> None:
        raise RuntimeError("gh run rerun failed: HTTP 403")

    monkeypatch.setattr(retry, "rerun_failed", boom)
    assert retry.main(["--repo", "owner/name"]) == 1


def test_cli_rejects_a_repo_without_an_owner() -> None:
    assert retry.main(["--repo", "xPST"]) == 2


def test_cli_fixture_mode_is_offline_and_machine_readable(capsys) -> None:
    code = retry.main(
        [
            "--fixture",
            str(FIXTURES / "capacity-cancelled-two-macos-legs.json"),
            "--fixture",
            str(FIXTURES / "genuine-macos-failure.json"),
            "--json",
        ]
    )
    assert code == 0
    payload = json.loads(capsys.readouterr().out)
    assert [entry["action"] for entry in payload] == ["rerun", "skip"]
    assert payload[0]["cancelled_jobs"] == ["macos-latest / Python 3.10", "macos-latest / Python 3.12"]


def test_cli_fixture_mode_reports_an_unreadable_fixture(tmp_path, capsys) -> None:
    broken = tmp_path / "broken.json"
    broken.write_text("{not json", encoding="utf-8")
    assert retry.main(["--fixture", str(broken)]) == 2
    assert "cannot read fixture" in capsys.readouterr().err


def test_the_script_runs_as_a_subprocess_without_a_token() -> None:
    """The scheduled lane runs it with only GH_TOKEN; fixture mode must need nothing else."""
    completed = subprocess.run(
        [sys.executable, str(SCRIPT), "--fixture", str(FIXTURES / "all-green.json")],
        capture_output=True,
        text=True,
        check=False,
        cwd=str(ROOT),
    )
    assert completed.returncode == 0, completed.stderr
    assert "SKIP" in completed.stdout


# --- Workflow wiring -------------------------------------------------------


def _workflow() -> dict:
    return yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))


def test_workflow_is_scheduled_and_dispatchable() -> None:
    # `on:` is parsed as the boolean True by YAML 1.1, so read the raw key set.
    triggers = _workflow()[True]
    assert triggers["schedule"] == [{"cron": "*/30 * * * *"}]
    assert "workflow_dispatch" in triggers


def test_workflow_fires_on_ci_completion() -> None:
    """`schedule` alone produced zero runs in six ticks; `workflow_run` is the trigger.

    Measured 2026-12-01/02: after this lane merged at 22:11Z, six 30-minute cron
    ticks elapsed with no `event: "schedule"` run anywhere in the repo, while
    GitHub's scheduler was demonstrably healthy for other public repos. Both
    runs that ever executed were human `workflow_dispatch`. So the automatic
    trigger has to be the CI run's own completion event.
    """
    triggers = _workflow()[True]
    assert triggers["workflow_run"] == {"workflows": ["CI"], "types": ["completed"]}


def test_workflow_run_trigger_is_restricted_to_main() -> None:
    """A `pull_request` CI run must not spend a runner classifying itself."""
    job = _workflow()["jobs"]["retry"]
    condition = " ".join(str(job["if"]).split())
    assert "github.event_name != 'workflow_run'" in condition
    assert "github.event.workflow_run.head_branch == 'main'" in condition


def test_workflow_self_check_runs_before_the_live_classify_step() -> None:
    """A regressed classifier must fail the lane before it can fire a re-run."""
    steps = _workflow()["jobs"]["retry"]["steps"]
    names = [str(step.get("name", "")) for step in steps]
    self_check = names.index("Classifier self-check against captured runs")
    live = names.index("Classify and re-run")
    assert self_check < live, names


def test_the_probe_harness_is_not_on_the_default_branch() -> None:
    """The probe was a push-triggered harness armed on `main`; the fixtures are the evidence.

    `.github/probe-mode` was committed as `genuine-2` and `ci-macos-probe.yml`
    triggered on `push: paths: [".github/probe-mode"]`, so any later commit
    touching that file -- including the cleanup that deletes it -- started a run,
    and setting it to `genuine` re-armed a deliberately red probe on `main`.
    """
    assert not (ROOT / ".github" / "probe-mode").exists()
    assert not (ROOT / ".github" / "workflows" / "ci-macos-probe.yml").exists()


def test_workflow_has_the_actions_write_permission_gh_rerun_needs() -> None:
    assert _workflow()["permissions"]["actions"] == "write"


def test_workflow_serialises_its_own_ticks() -> None:
    concurrency = _workflow()["concurrency"]
    assert concurrency["cancel-in-progress"] is False


def test_the_schedule_trigger_is_documented_as_unobserved() -> None:
    """`schedule` has never fired here; the file must not call it a working backstop.

    Measured 2026-12-02: `event=schedule` total_count is 0 repo-wide and this is
    the only scheduled workflow, so a comment claiming it catches dropped events
    would be a claim nothing observed. `workflow_run` is the proven trigger.
    """
    text = WORKFLOW.read_text(encoding="utf-8")
    assert "DECLARED BUT NEVER OBSERVED" in text
    flat = " ".join(text.split())
    assert "`workflow_run` is the only # trigger proven to fire" in flat


def test_workflow_never_uses_continue_on_error() -> None:
    """`continue-on-error` would hide a real macOS failure -- the opposite of the goal.

    Checked on the parsed structure, not the raw text: the file's own comment
    explains why the key is absent, and a text search would match that comment.
    """
    workflow = _workflow()
    for job in workflow["jobs"].values():
        assert "continue-on-error" not in job
        for step in job.get("steps", []):
            assert "continue-on-error" not in step


def test_workflow_runs_the_classifier_against_main() -> None:
    steps = _workflow()["jobs"]["retry"]["steps"]
    run_text = "\n".join(str(step.get("run", "")) for step in steps)
    assert "scripts/ci_macos_retry.py" in run_text
    # The branch and workflow file are inputs defaulting to main/ci.yml, so a
    # dispatch can point the same classifier at a branch under test without
    # editing the workflow.
    triggers = _workflow()[True]
    inputs = triggers["workflow_dispatch"]["inputs"]
    assert inputs["branch"]["default"] == "main"
    assert inputs["workflow"]["default"] == "ci.yml"
    env = next(step for step in steps if step.get("name") == "Classify and re-run")["env"]
    assert env["BRANCH"] == "${{ inputs.branch || 'main' }}"
    assert env["WORKFLOW_FILE"] == "${{ inputs.workflow || 'ci.yml' }}"
    assert '--branch "$BRANCH"' in run_text
    assert '--workflow "$WORKFLOW_FILE"' in run_text


def test_workflow_self_checks_every_captured_fixture() -> None:
    """A classifier change cannot land without its own evidence executing."""
    steps = _workflow()["jobs"]["retry"]["steps"]
    run_text = "\n".join(str(step.get("run", "")) for step in steps)
    for fixture in sorted(FIXTURES.glob("*.json")):
        assert fixture.name in run_text, f"{fixture.name} is not exercised by the workflow"


def test_ci_workflow_still_has_no_continue_on_error_on_the_matrix() -> None:
    """The retry lane exists so the matrix does NOT need to swallow failures."""
    ci = yaml.safe_load((ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8"))
    test_job = ci["jobs"]["test"]
    assert "continue-on-error" not in test_job
    for step in test_job["steps"]:
        assert "continue-on-error" not in step
