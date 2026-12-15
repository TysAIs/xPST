"""The Python archive tag must never fire a release lane.

`v1.3.0-python-archive` is the tag the Python tree is archived under when the
Rust engine replaces it. It is a source snapshot, not a release: it carries no
installers, no wheel and no updater artifacts, and it must not create a public
GitHub release, attempt a PyPI upload, or advertise itself to installed clients.

It is a trap because `v*.*.*` matches it. The trailing `*` swallows
`0-python-archive`, so every lane that filtered on `v*.*.*` fired on it. The
fix is a negative pattern in the `tags:` list of the three filtered lanes, a
`tags-ignore` on the one unfiltered lane, and a job-level plus shell-level guard
on the two lanes whose trigger cannot be filtered by tag name at all.

These tests pin the *semantics*, not just the literal lists: the glob check
below proves `v*.*.*` really does match the archive tag, so a future edit that
drops the exclusion fails here instead of publishing a release.
"""

from __future__ import annotations

import fnmatch
import re
import sys
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"

ARCHIVE_TAG = "v1.3.0-python-archive"
# Every tag the archive lane may be cut under, plus the tags that must keep
# working. The exclusion is a pattern, so it has to hold for all of them.
ARCHIVE_TAGS = ("v1.3.0-python-archive", "v2.0.0-python-archive", "v10.20.30-python-archive")
RELEASE_TAGS = ("v1.2.1", "v1.3.0", "v2.0.0", "v1.3.0-rc.1", "v1.3.0+build.5")
DRYRUN_TAGS = ("dryrun-tauri-1", "dryrun-tauri-42")


def _triggers(name: str) -> dict:
    """The `on:` block, with YAML's boolean coercion of the key undone."""
    text = (WORKFLOWS / name).read_text(encoding="utf-8")
    text = re.sub(r"^on:", "'on':", text, count=1, flags=re.MULTILINE)
    return yaml.safe_load(text)["on"]


def _workflow(name: str) -> dict:
    text = (WORKFLOWS / name).read_text(encoding="utf-8")
    text = re.sub(r"^on:", "'on':", text, count=1, flags=re.MULTILINE)
    return yaml.safe_load(text)


def _matches(patterns: list[str], ref: str) -> bool:
    """GitHub's include/exclude evaluation for a `tags:` list.

    A negative pattern excludes a ref that an earlier positive pattern
    included; order matters, which is why the exclusion must follow `v*.*.*`.
    """
    included = False
    for pattern in patterns:
        if pattern.startswith("!"):
            if fnmatch.fnmatchcase(ref, pattern[1:]):
                included = False
        elif fnmatch.fnmatchcase(ref, pattern):
            included = True
    return included


# ---------------------------------------------------------------------------
# The trap itself: the positive pattern alone matches the archive tag
# ---------------------------------------------------------------------------


def test_the_version_tag_glob_really_does_match_the_archive_tag() -> None:
    """Without this, the exclusion below would be untested decoration.

    `v*.*.*` is not anchored to a SemVer shape: `*` matches any run of
    characters, so `v1.3.0-python-archive` satisfies it. This is the whole
    reason the archive tag is dangerous, so it is asserted rather than assumed.
    """
    for tag in ARCHIVE_TAGS:
        assert fnmatch.fnmatchcase(tag, "v*.*.*"), tag


# ---------------------------------------------------------------------------
# The three lanes that filter on `tags:`
# ---------------------------------------------------------------------------


def test_the_three_filtered_lanes_exclude_the_archive_tag() -> None:
    for name in ("release.yml", "publish-pypi.yml", "tauri-release.yml"):
        tags = _triggers(name)["push"]["tags"]
        assert "!v*-python-archive" in tags, f"{name} does not exclude the archive tag"
        # `tags` and `tags-ignore` on one event is an invalid workflow file, so
        # the exclusion has to be a negative pattern, never a second filter.
        assert "tags-ignore" not in _triggers(name)["push"], f"{name} sets both tag filters"

        for tag in ARCHIVE_TAGS:
            assert not _matches(tags, tag), f"{name} still fires on {tag}"
        for tag in RELEASE_TAGS:
            assert _matches(tags, tag), f"{name} no longer fires on the release tag {tag}"

    # The dry-run lane is a documented feature of tauri-release.yml and must
    # survive the exclusion.
    tauri_tags = _triggers("tauri-release.yml")["push"]["tags"]
    for tag in DRYRUN_TAGS:
        assert _matches(tauri_tags, tag), f"tauri-release.yml no longer fires on {tag}"


def test_the_exclusion_follows_the_pattern_it_qualifies() -> None:
    """Order matters: a negative pattern before its positive one is a no-op."""
    for name in ("release.yml", "publish-pypi.yml", "tauri-release.yml"):
        tags = _triggers(name)["push"]["tags"]
        assert tags.index("!v*-python-archive") > tags.index("v*.*.*"), name


# ---------------------------------------------------------------------------
# The unfiltered lane: public-safety.yml
# ---------------------------------------------------------------------------


def test_public_safety_ignores_the_archive_tag_and_still_runs_on_branches() -> None:
    push = _triggers("public-safety.yml")["push"]

    assert push["tags-ignore"] == ["v*-python-archive"]
    assert "tags" not in push, "tags and tags-ignore cannot both be set on one event"
    # A filter on one ref kind makes the workflow ignore the other, so
    # `tags-ignore` alone would stop the scan running on branch pushes. `'**'`
    # is GitHub's default for an unfiltered push, so branch behaviour is
    # unchanged -- and `branches-ignore: ['**']` would disable the scan.
    assert push["branches"] == ["**"]
    assert "branches-ignore" not in push

    for tag in ARCHIVE_TAGS:
        assert fnmatch.fnmatchcase(tag, "v*-python-archive"), tag
    for tag in RELEASE_TAGS:
        assert not fnmatch.fnmatchcase(tag, "v*-python-archive"), tag


# ---------------------------------------------------------------------------
# The two lanes whose trigger cannot be filtered by tag name
# ---------------------------------------------------------------------------


def test_publish_updater_guards_the_archive_tag_at_job_and_step_level() -> None:
    """A `release` event cannot be filtered in `on:`, so the guard is in the job.

    Without it, publishing the archive tag as a release would advertise it to
    every installed client as an update.
    """
    workflow = _workflow("publish-updater.yml")
    condition = " ".join(str(workflow["jobs"]["publish"]["if"]).split())

    assert "!contains(github.event.release.tag_name, '-python-archive')" in condition
    assert "!contains(github.event.workflow_run.head_branch, '-python-archive')" in condition
    # The original trigger set must survive the added conjuncts.
    assert "github.event_name == 'workflow_dispatch'" in condition
    assert "github.event_name == 'release'" in condition
    assert "github.event.workflow_run.conclusion == 'success'" in condition

    # And the shell guard, so a future trigger cannot reopen the hole.
    steps = workflow["jobs"]["publish"]["steps"]
    resolve = next(step for step in steps if step.get("id") == "release")
    script = str(resolve["run"])
    assert "*-python-archive)" in script
    # The refusal must come before the SemVer regex, which accepts the archive
    # tag as a prerelease (`1.3.0-python-archive`).
    assert script.index("*-python-archive)") < script.index("^v?[0-9]+")


def test_install_e2e_guards_the_archive_tag_at_job_and_step_level() -> None:
    """The archive tag ships no installers, so there is nothing to install-test."""
    workflow = _workflow("published-artifact-install-e2e.yml")
    job = workflow["jobs"]["install-published-artifact"]
    condition = " ".join(str(job["if"]).split())

    assert "!contains(github.event.release.tag_name, '-python-archive')" in condition
    assert "!contains(inputs.tag, '-python-archive')" in condition

    resolve = next(step for step in job["steps"] if step.get("id") == "tag")
    script = str(resolve["run"])
    assert "*-python-archive)" in script
    # The refusal must come before the tag is published as a step output, or
    # the later steps would run against an empty tag.
    assert script.index("*-python-archive)") < script.index('echo "tag=$TAG"')


def test_install_e2e_skips_every_step_that_needs_a_resolved_tag() -> None:
    """A refused tag leaves `steps.tag.outputs.tag` empty.

    The guard exits 0 without writing the output, so every step that consumes
    it must be gated on it -- otherwise the harness runs with an empty
    `--release` and fails on a missing asset instead of skipping cleanly.
    """
    job = _workflow("published-artifact-install-e2e.yml")["jobs"]["install-published-artifact"]
    tag_gate = "steps.tag.outputs.tag != ''"

    consumers = [step for step in job["steps"] if "steps.tag.outputs" in str(step.get("run", ""))]
    assert consumers, "no step consumes the resolved tag; this test would prove nothing"
    for step in consumers:
        assert tag_gate in str(step.get("if", "")), f"step {step.get('name')!r} runs without a resolved tag"

    # The evidence steps are `always()` on purpose: a skipped leg must still
    # report why it produced nothing.
    for name in ("Summarise the evidence", "Attach the machine-readable evidence"):
        step = next(s for s in job["steps"] if s.get("name") == name)
        assert step["if"] == "always()"


# ---------------------------------------------------------------------------
# The shell guards, executed
# ---------------------------------------------------------------------------
#
# POSIX only. Both jobs are `runs-on: ubuntu-latest`, so the step bodies are only
# ever executed by bash on Linux. On a Windows runner `bash` resolves to
# `C:\Windows\System32\bash.exe`, the WSL launcher, which exits with "Windows
# Subsystem for Linux has no installed distributions" -- a failure that says
# nothing about the guard. Same convention as test_commit_identity_guard.py.
posix_only = pytest.mark.skipif(
    sys.platform == "win32", reason="the CI jobs run the step bodies under bash on ubuntu-latest"
)


def _run_guard(script: str, tag: str, tmp_path: Path) -> tuple[int, str, str]:
    """Run a workflow's tag-resolution step body with a synthetic event.

    Returns ``(exit_code, github_output, stdout)``. The two guards report
    differently on purpose: publish-updater writes a `reason=` line to
    `$GITHUB_OUTPUT`, the install E2E step prints a `::notice::` annotation.
    """
    import os
    import subprocess

    output = tmp_path / "github_output"
    output.write_text("", encoding="utf-8")
    env = {
        **os.environ,
        "GITHUB_OUTPUT": str(output),
        "EVENT_NAME": "release",
        "EVENT_TAG": tag,
        "RUN_BRANCH": "",
        "INPUT_TAG": tag,
    }
    # The step bodies interpolate `${{ ... }}` expressions; substitute the two
    # this guard reads so the script is runnable outside Actions.
    script = script.replace("${{ github.event.release.tag_name || inputs.tag }}", tag)
    script = script.replace("${{ github.event_name }}", "release")
    script = script.replace("${{ github.event.release.tag_name }}", tag)
    script = script.replace("${{ github.event.workflow_run.head_branch }}", "")
    script = script.replace("${{ inputs.release_tag }}", tag)
    script = script.replace("${{ matrix.leg }}", "linux-deb")
    script = script.replace("${{ matrix.platform }}", "linux")
    result = subprocess.run(
        ["bash", "-c", script],
        capture_output=True,
        text=True,
        env=env,
        cwd=ROOT,
        timeout=120,
    )
    return result.returncode, output.read_text(encoding="utf-8"), result.stdout


@posix_only
def test_publish_updater_shell_guard_refuses_the_archive_tag(tmp_path: Path) -> None:
    workflow = _workflow("publish-updater.yml")
    resolve = next(step for step in workflow["jobs"]["publish"]["steps"] if step.get("id") == "release")

    code, output, _stdout = _run_guard(str(resolve["run"]), ARCHIVE_TAG, tmp_path)

    assert code == 0, "the guard must skip, not fail the run"
    assert "tag=" not in output, "the archive tag was accepted as a release tag"
    assert "python archive tag" in output.lower()


@posix_only
def test_publish_updater_shell_guard_still_accepts_a_release_tag(tmp_path: Path) -> None:
    """The negative control: the guard must not refuse real releases."""
    workflow = _workflow("publish-updater.yml")
    resolve = next(step for step in workflow["jobs"]["publish"]["steps"] if step.get("id") == "release")

    code, output, _stdout = _run_guard(str(resolve["run"]), "v1.3.0", tmp_path)

    assert code == 0
    assert "tag=v1.3.0" in output


@posix_only
def test_install_e2e_shell_guard_refuses_the_archive_tag(tmp_path: Path) -> None:
    workflow = _workflow("published-artifact-install-e2e.yml")
    resolve = next(step for step in workflow["jobs"]["install-published-artifact"]["steps"] if step.get("id") == "tag")

    code, output, stdout = _run_guard(str(resolve["run"]), ARCHIVE_TAG, tmp_path)

    assert code == 0, "the guard must skip, not fail the run"
    assert "tag=" not in output
    assert "python archive tag" in stdout.lower()


@posix_only
def test_install_e2e_shell_guard_still_accepts_a_release_tag(tmp_path: Path) -> None:
    workflow = _workflow("published-artifact-install-e2e.yml")
    resolve = next(step for step in workflow["jobs"]["install-published-artifact"]["steps"] if step.get("id") == "tag")

    code, output, _stdout = _run_guard(str(resolve["run"]), "v1.3.0", tmp_path)

    assert code == 0
    assert "tag=v1.3.0" in output
    assert "version=1.3.0" in output
