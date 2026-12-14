"""The commit-identity guard must fire on a personal address and stay quiet otherwise.

``scripts/check_commit_identities.py`` exists because ``scripts/scan_public_safety.py``
scans file *content*: nothing in CI looked at ``%ae``/``%ce``, so a commit authored
with a personal mailbox reached public ``main`` and is still harvestable from
``git log``. A guard that never fires is worse than no guard, so both directions
are pinned here against real fixture repositories.

Two properties matter beyond "it fires":

* **Range scoping.** The leak that motivated the guard is already in ``main``'s
  history. A guard that walked all of history would fail forever and block every
  pull request, so the range under test is what decides -- proven by a fixture
  whose history contains a personal commit while the range after it is clean.
* **Masked output.** The finding is printed into a public CI log, so it must name
  the commit without reproducing the address.

Every planted address is fictional and assembled from fragments at runtime, so
this file's own text carries no contiguous address for the tree scanner to find.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "check_commit_identities.py"
WORKFLOW = ROOT / ".github" / "workflows" / "public-safety.yml"

# --- Synthetic identities (assembled so the source text stays clean) -------
# A personal mailbox shape: a free-mail provider, which is exactly what leaked.
PERSONAL_DOMAIN = "gmail" + "." + "com"
PERSONAL_LOCAL = "some" + "one"
PERSONAL_EMAIL = PERSONAL_LOCAL + "@" + PERSONAL_DOMAIN
# The identity every contributor is told to use. Assembled from fragments so
# this file's own text carries no contiguous address for the tree scanner.
NOREPLY_EMAIL = "137817957+" + "Tys" + "AIs" + "@" + "users.noreply.github.com"
GITHUB_MERGE_EMAIL = "noreply" + "@" + "github.com"
AGENT_EMAIL = "swe" + "@" + "xpst" + "." + "local"
RESERVED_EMAIL = "someone" + "@" + "example" + "." + "test"


def _git_env(home: Path) -> dict[str, str]:
    """The real environment with the git identity pinned.

    Inherit rather than replace: a stripped environment breaks on Windows,
    where the interpreter needs ``SYSTEMROOT`` (and friends) to start at all --
    a child ``python`` then dies with "Fatal Python error:
    _Py_HashRandomization_Init: failed to get random numbers to initialize
    Python" before it can run a single line of the guard. ``HOME`` is pinned so
    git cannot read the developer's own config, and ``GIT_CONFIG_NOSYSTEM``
    keeps a system-wide config out of the fixture.
    """
    env = dict(os.environ)
    env.update(
        {
            "HOME": str(home),
            "USERPROFILE": str(home),  # Windows' HOME
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "Tester",
            "GIT_COMMITTER_NAME": "Tester",
            "GIT_AUTHOR_EMAIL": NOREPLY_EMAIL,
            "GIT_COMMITTER_EMAIL": NOREPLY_EMAIL,
        }
    )
    return env


def _run(repo: Path, *args: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        cwd=repo,
        check=True,
        capture_output=True,
        text=True,
        env=env or _git_env(repo),
    )


def _init_repo(path: Path) -> Path:
    """Create a fixture repo with one clean base commit.

    The base commit matters: every test scans ``HEAD~1..HEAD``, which needs a
    parent to exist. It also makes the range-scoping test meaningful, because
    the leak then sits *inside* history rather than at the root.
    """
    path.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "-q", "-b", "main"], cwd=path, check=True, capture_output=True)
    _run(path, "config", "user.name", "Tester")
    _run(path, "config", "user.email", NOREPLY_EMAIL)
    _commit(path, "base", author=NOREPLY_EMAIL)
    return path


def _commit(repo: Path, message: str, *, author: str, committer: str | None = None) -> str:
    """Create one commit with an explicit author and committer identity.

    The committer defaults to the clean noreply identity so a test that plants a
    personal *author* isolates that one side; pass ``committer=`` to plant the
    other.
    """
    env = _git_env(repo)
    env["GIT_AUTHOR_EMAIL"] = author
    env["GIT_COMMITTER_EMAIL"] = committer or NOREPLY_EMAIL
    (repo / "file.txt").write_text(f"{message}\n", encoding="utf-8")
    _run(repo, "add", "-A", env=env)
    _run(repo, "commit", "-q", "-m", message, env=env)
    return _run(repo, "rev-parse", "HEAD").stdout.strip()


def _guard(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), "--repo", str(repo), *args],
        capture_output=True,
        text=True,
        check=False,
        env=_git_env(repo),
    )


# --- Both directions ------------------------------------------------------


def test_clean_noreply_commit_passes(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "clean", author=NOREPLY_EMAIL)

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr
    assert "OK" in result.stdout


def test_personal_author_email_fails(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    sha = _commit(repo, "leak", author=PERSONAL_EMAIL)

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert sha[:12] in result.stdout
    assert "author" in result.stdout


def test_personal_committer_email_fails_even_when_author_is_clean(tmp_path):
    """A clean author does not excuse a personal committer: both are published."""
    repo = _init_repo(tmp_path / "repo")
    sha = _commit(repo, "leak", author=NOREPLY_EMAIL, committer=PERSONAL_EMAIL)

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert sha[:12] in result.stdout
    assert "committer" in result.stdout


# --- The masked output must not reproduce the address ---------------------


def test_masked_output_contains_no_literal_address(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "leak", author=PERSONAL_EMAIL)

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1
    combined = result.stdout + result.stderr
    # The whole point: a public CI log must not hand a scraper the address.
    assert "@" + PERSONAL_DOMAIN not in combined
    assert PERSONAL_DOMAIN not in combined
    assert PERSONAL_LOCAL not in combined
    # ...but it must still be actionable, so the masked shape is present.
    assert "***@" in combined


def test_json_output_masks_the_address_too(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "leak", author=PERSONAL_EMAIL)

    result = _guard(repo, "--range", "HEAD~1..HEAD", "--json")

    assert result.returncode == 1
    payload = json.loads(result.stdout)
    assert payload["ok"] is False
    assert payload["commits_scanned"] == 1
    assert payload["range"] == "HEAD~1..HEAD"
    assert [finding["role"] for finding in payload["findings"]] == ["author"]
    assert PERSONAL_DOMAIN not in result.stdout
    assert PERSONAL_LOCAL not in result.stdout


# --- Accepted identities --------------------------------------------------


@pytest.mark.parametrize(
    "address",
    [NOREPLY_EMAIL, GITHUB_MERGE_EMAIL, AGENT_EMAIL, RESERVED_EMAIL],
    ids=["github-noreply", "github-web-flow", "agent-local", "reserved-test-tld"],
)
def test_accepted_identities_pass(tmp_path, address):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "clean", author=address)

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr


# --- Classification edge cases -------------------------------------------
# The lookalikes matter more than the happy paths: a guard that accepts
# ``x@users.noreply.github.com.attacker.com`` because it "ends with" the
# noreply domain is a guard that never fires on the thing it exists to catch.
# ``_tld`` returning "" for a dotless domain was a real bug found by probing
# (``x@test`` was rejected although ``test`` is a reserved single-label name).


def _load_guard():
    import importlib.util

    spec = importlib.util.spec_from_file_location("check_commit_identities", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["check_commit_identities"] = module
    spec.loader.exec_module(module)
    return module


@pytest.mark.parametrize(
    ("address", "allowed"),
    [
        # accepted
        (NOREPLY_EMAIL, True),
        ("Tys" + "AIs" + "@" + "users.noreply.github.com", True),
        (GITHUB_MERGE_EMAIL, True),
        (AGENT_EMAIL, True),
        ("bot" + "@" + "xpst" + "." + "local", True),
        (RESERVED_EMAIL, True),
        ("someone" + "@" + "example" + "." + "com", True),
        ("x" + "@" + "test", True),  # bare reserved single-label name
        ("x" + "@" + "local", True),  # bare mDNS name
        ("X" + "@" + "USERS.NOREPLY.GITHUB.COM", True),  # case-insensitive
        # rejected -- lookalikes first
        ("x" + "@" + "users.noreply.github.com" + "." + "attacker.com", False),
        ("x" + "@" + "users.noreply.github.com" + "." + "evil", False),
        ("x" + "@" + "evil" + "." + "local" + "." + "attacker.com", False),
        ("x" + "@" + "example" + "." + "com" + "." + "evil", False),
        ("x" + "@" + "github" + "." + "com", False),
        ("x" + "@" + "noreply" + "." + "github" + "." + "com", False),
        ("x" + "@" + "notlocal", False),
        ("x" + "@" + "mytest", False),
        # rejected -- the real shapes
        (PERSONAL_EMAIL, False),
        ("x" + "@" + "proton" + "." + "me", False),
        ("X" + "@" + "GMAIL" + "." + "COM", False),
        # rejected -- fail closed on junk
        ("", False),
        ("   ", False),
        ("no-at-sign", False),
    ],
)
def test_address_classification(address, allowed):
    guard = _load_guard()

    assert guard.is_allowed(address) is allowed, f"{address!r} should be allowed={allowed}"


def test_dotless_placeholder_needs_the_allowlist(tmp_path):
    """``p@l`` is not auto-accepted: a dotless domain is not a reserved name.

    It is in the checked-in allow list with a reason, which is the mechanism
    for an identity that is genuinely not personal but is not a known shape.
    """
    guard = _load_guard()

    assert guard.is_allowed("p" + "@" + "l") is False
    assert guard.is_allowed("p" + "@" + "l", ["p" + "@" + "l"]) is True


def test_checked_in_allowlist_clears_real_main_history():
    """The checked-in allow list must make every commit after the leak pass.

    This is the regression that matters operationally: the guard runs on a PR
    range, so any identity already on ``main`` that the allow list does not
    cover turns every later branch red. It caught exactly that on 2026-12-01 --
    the project's own ``noreply@`` role address on its own domain was rejected
    and three merged commits failed the scan.

    The fix is a shape rule, not an allow-list entry: a ``noreply@`` local part
    names no mailbox and no person, so it is accepted on any domain. A personal
    mailbox on that same domain must still fail.
    """
    guard = _load_guard()
    allowlist, problems = guard.load_allowlist(ROOT / guard.ALLOW_FILE_NAME)

    assert problems == [], problems
    project_role = "noreply" + "@" + "tys" + "ais" + "." + "dev"
    # The project role address is covered by the shape rule...
    assert guard.is_allowed(project_role, allowlist) is True
    # ...but the exemption is the local part, not the domain: a personal
    # mailbox on the same domain must still fail.
    assert guard.is_allowed("someone" + "@" + "tys" + "ais" + "." + "dev", allowlist) is False
    # And the real leak is still caught, allow list or not.
    assert guard.is_allowed(PERSONAL_EMAIL, allowlist) is False


def test_allowlisted_address_with_a_reason_passes(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "placeholder", author=PERSONAL_EMAIL)
    (repo / ".commit-identity-allowlist").write_text(
        f"# test fixture\n{PERSONAL_EMAIL}  fictional placeholder for this test\n",
        encoding="utf-8",
    )

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr


def test_allowlist_entry_without_a_reason_is_a_usage_error(tmp_path):
    """An unexplained exemption is how an allow list rots into a blanket bypass."""
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "clean", author=NOREPLY_EMAIL)
    (repo / ".commit-identity-allowlist").write_text(f"{PERSONAL_EMAIL}\n", encoding="utf-8")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 2, result.stdout + result.stderr
    assert "no reason" in result.stderr
    # The usage error must not leak the address either.
    assert PERSONAL_DOMAIN not in result.stdout + result.stderr


# --- Range scoping: the property that keeps the existing leak from blocking CI


def test_range_scoping_ignores_a_personal_commit_outside_the_range(tmp_path):
    """The guard must pass on new commits even though history already carries a leak.

    This is the whole reason the guard takes a range: the 2026-11-23 commit is
    public and permanent, so a whole-history gate would fail every pull request
    forever. Scanning ``leak..HEAD`` must be clean while ``root..HEAD`` is not.
    """
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "initial", author=NOREPLY_EMAIL)
    leak_sha = _commit(repo, "leak", author=PERSONAL_EMAIL)
    _commit(repo, "after", author=NOREPLY_EMAIL)

    after_leak = _guard(repo, "--range", f"{leak_sha}..HEAD")
    whole_history = _guard(repo, "--range", "HEAD~3..HEAD")

    assert after_leak.returncode == 0, after_leak.stdout + after_leak.stderr
    assert "0 commit(s)" not in after_leak.stdout  # it really did scan the new commit
    assert whole_history.returncode == 1, whole_history.stdout + whole_history.stderr
    assert leak_sha[:12] in whole_history.stdout


def test_base_and_head_flags_are_equivalent_to_range(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "clean", author=NOREPLY_EMAIL)

    result = _guard(repo, "--base", "HEAD~1", "--head", "HEAD")

    assert result.returncode == 0, result.stdout + result.stderr
    assert "HEAD~1..HEAD" in result.stdout


# --- Usage errors ---------------------------------------------------------


def test_unresolvable_range_exits_2(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "clean", author=NOREPLY_EMAIL)

    result = _guard(repo, "--range", "no-such-ref..HEAD")

    assert result.returncode == 2, result.stdout + result.stderr


def test_missing_range_exits_2(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "clean", author=NOREPLY_EMAIL)

    result = _guard(repo)

    assert result.returncode == 2
    assert "no range given" in result.stderr


def test_range_and_base_together_is_rejected(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "clean", author=NOREPLY_EMAIL)

    result = _guard(repo, "--range", "HEAD~1..HEAD", "--base", "HEAD~1", "--head", "HEAD")

    assert result.returncode == 2


# --- Fail closed: an empty scan must never read as a clean scan -----------
# A guard that reports "OK: 0 commit(s)" is worse than no guard: it is a green
# check that proves nothing. Both shapes below reach the scanner as an empty
# commit list while `git rev-list` exits 0, so the script has to reject them
# itself rather than trust git's exit status.


@pytest.mark.parametrize(
    "rev_range",
    ["..HEAD", "HEAD..", "..", "HEAD..HEAD"],
    ids=["empty-base", "empty-head", "both-empty", "zero-commits"],
)
def test_empty_or_zero_commit_range_exits_2(tmp_path, rev_range):
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "clean", author=NOREPLY_EMAIL)

    result = _guard(repo, "--range", rev_range)

    assert result.returncode == 2, result.stdout + result.stderr
    # The failure mode this pins: a green "OK: 0 commit(s)".
    assert "OK" not in result.stdout
    assert "0 commit(s), no personal" not in result.stdout


def test_empty_base_range_does_not_bless_a_personal_commit(tmp_path):
    """The exact production shape: an unset base variable, a leaky head.

    ``..HEAD`` is what the workflow produced when ``git merge-base`` failed and
    the assignment swallowed the error. It must be a usage error, not a pass.
    """
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "leak", author=PERSONAL_EMAIL)

    result = _guard(repo, "--range", "..HEAD")

    assert result.returncode == 2, result.stdout + result.stderr
    assert "empty endpoint" in result.stderr
    assert PERSONAL_DOMAIN not in result.stdout + result.stderr


def test_resolve_range_rejects_an_empty_scan_directly(tmp_path):
    """The library entry point fails closed too, not just the CLI wrapper."""
    guard = _load_guard()
    repo = _init_repo(tmp_path / "repo")
    _commit(repo, "clean", author=NOREPLY_EMAIL)

    for bad in ("..HEAD", "HEAD..HEAD"):
        with pytest.raises(guard.RangeError):
            guard.resolve_range(repo, bad)
    # A real range still resolves.
    assert guard.resolve_range(repo, "HEAD~1..HEAD") == "HEAD~1..HEAD"


# --- CI wiring ------------------------------------------------------------


def _identity_job() -> dict:
    data = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    jobs = data["jobs"]
    matches = [job for job in jobs.values() if "check_commit_identities.py" in str(job)]
    assert len(matches) == 1, f"expected exactly one commit-identity job, found {len(matches)}"
    return matches[0]


def test_ci_job_runs_the_guard_on_the_push_and_pr_range_only():
    """The job must scan the event's own range, never the whole history.

    ``fetch-depth: 0`` is required for the range to resolve, and the range
    expression must come from the event (``before..sha`` on a push,
    ``base..head`` on a pull request) -- a bare ``HEAD`` or a full-history walk
    would fail on the 2026-11-23 commit and block every PR.

    The last assertion is the one a tamper test found missing: rewriting the
    guard invocation to ``$(git rev-list --max-parents=0 HEAD)..HEAD`` keeps
    every other property here intact (the script is still called, the event
    contexts are still read, nothing is ``--no-fail``) while turning the gate
    into a permanent red on the existing leak. So the *argument* the script is
    invoked with is pinned to the ``$RANGE`` the step computed.
    """
    job = _identity_job()
    steps = job["steps"]

    checkout = next(step for step in steps if "checkout" in str(step.get("uses", "")))
    assert checkout.get("with", {}).get("fetch-depth") == 0, "the range cannot resolve without full history"

    run_text = "\n".join(str(step.get("run", "")) for step in steps)
    # The event contexts are read through `env:` and consumed in `run:`, so the
    # wiring check has to look at the whole job, not just the shell text.
    job_text = yaml.safe_dump(job)
    assert "check_commit_identities.py" in run_text
    assert "github.event.before" in job_text, "a push must scan before..sha"
    assert "github.event.pull_request.base.sha" in job_text, "a PR must scan base..head"
    assert "--no-fail" not in run_text, "the guard must gate, not report"

    # The scanned range is the one derived from the event, not a history walk.
    assert 'RANGE="${BASE}..${HEAD}"' in run_text, "the range must be built from the event's base and head"
    assert 'check_commit_identities.py --range "$RANGE"' in run_text, (
        "the guard must be invoked with the event-derived $RANGE"
    )
    # A whole-history walk is the failure mode this job exists to avoid.
    assert "--all" not in run_text
    assert "rev-list --all" not in run_text
    assert "max-parents=0" not in run_text, "a root..HEAD walk fails on the existing leak forever"


def test_ci_job_is_gating_and_prints_the_range_it_scanned():
    job = _identity_job()
    run_text = "\n".join(str(step.get("run", "")) for step in job["steps"])

    # The range is echoed into the log so a reader can see what was covered.
    assert "range" in run_text.lower()
    assert "GITHUB_STEP_SUMMARY" in run_text or "echo" in run_text


# --- The step body itself, executed ---------------------------------------
# The wiring assertions above read the YAML; these run the step's own shell
# against a fixture remote. That distinction is the whole point: the fallback
# for a new branch used to fail OPEN (an empty BASE produced `..<head>`, the
# guard scanned 0 commits and exited 0) and no YAML assertion could see it,
# because the YAML was correct about *which* range it meant to scan.
#
# POSIX only: the job is `runs-on: ubuntu-latest`, so the step body is only ever
# executed by bash on Linux. On a Windows runner `bash` resolves to
# `C:\Windows\System32\bash.exe`, the WSL launcher, which exits with "Windows
# Subsystem for Linux has no installed distributions" -- a failure that says
# nothing about the guard.
posix_only = pytest.mark.skipif(
    sys.platform == "win32", reason="the CI job runs the step body under bash on ubuntu-latest"
)


def _step_body() -> str:
    job = _identity_job()
    steps = [step for step in job["steps"] if "check_commit_identities.py" in str(step.get("run", ""))]
    assert len(steps) == 1
    return str(steps[0]["run"])


def _run_step_body(repo: Path, *, event: str, before: str, after: str, home: Path) -> subprocess.CompletedProcess[str]:
    """Run the workflow's step body verbatim, without the runner's implicit ``bash -e``.

    The step declares ``set -uo pipefail`` itself, so that is the contract under
    test. Relying on ``-e`` to kill a failed assignment is exactly the accident
    that hid the fail-open path.
    """
    script = repo / "step-body.sh"
    script.write_text(_step_body(), encoding="utf-8")
    env = _git_env(home)
    env.update(
        {
            "EVENT_NAME": event,
            "PUSH_BEFORE": before,
            "PUSH_AFTER": after,
            "PR_BASE": "",
            "PR_HEAD": "",
            "DEFAULT_BRANCH": "main",
            "GITHUB_STEP_SUMMARY": str(home / "summary.md"),
        }
    )
    return subprocess.run(
        ["bash", str(script)],
        cwd=repo,
        capture_output=True,
        text=True,
        check=False,
        env=env,
    )


def _fixture_remote(tmp_path: Path) -> tuple[Path, Path]:
    """A bare remote with a clean ``main``, plus a clone of it.

    The clone carries a copy of the guard at ``scripts/`` because the step body
    invokes it by relative path, exactly as the checkout does in CI.
    """
    home = tmp_path / "home"
    home.mkdir()
    remote = tmp_path / "remote.git"
    subprocess.run(["git", "init", "-q", "--bare", str(remote)], check=True, capture_output=True)
    seed = tmp_path / "seed"
    seed.mkdir()
    subprocess.run(["git", "init", "-q", "-b", "main", str(seed)], check=True, capture_output=True)
    _run(seed, "config", "user.name", "Tester")
    _run(seed, "config", "user.email", NOREPLY_EMAIL)
    _commit(seed, "base", author=NOREPLY_EMAIL)
    _run(seed, "remote", "add", "origin", str(remote))
    _run(seed, "push", "-q", "origin", "HEAD:main")

    clone = tmp_path / "clone"
    subprocess.run(["git", "clone", "-q", str(remote), str(clone)], check=True, capture_output=True)
    # The bare remote's HEAD still names `master`, so the clone arrives with no
    # worktree; check `main` out explicitly.
    _run(clone, "checkout", "-q", "main")
    _run(clone, "config", "user.name", "Tester")
    _run(clone, "config", "user.email", NOREPLY_EMAIL)
    (clone / "scripts").mkdir()
    (clone / "scripts" / "check_commit_identities.py").write_text(SCRIPT.read_text(encoding="utf-8"), encoding="utf-8")
    return remote, clone


@posix_only
def test_step_body_fails_closed_on_an_orphan_branch(tmp_path):
    """A new branch with no common ancestor must not scan zero commits and pass.

    This is the reproduced defect: ``git merge-base origin/main <orphan>`` exits
    1, the old assignment left BASE empty, RANGE became ``..<head>``, and the
    guard printed ``OK: 0 commit(s)`` with exit 0 -- on a branch whose only
    commit carried a personal address.
    """
    _remote, clone = _fixture_remote(tmp_path)
    _run(clone, "checkout", "-q", "--orphan", "orphan")
    _run(clone, "rm", "-rq", "--cached", ".")
    leak_sha = _commit(clone, "leak on an orphan branch", author=PERSONAL_EMAIL)

    result = _run_step_body(
        clone,
        event="push",
        before="0" * 40,
        after=leak_sha,
        home=tmp_path / "home",
    )

    combined = result.stdout + result.stderr
    assert result.returncode != 0, combined
    # It must not report a clean scan of nothing.
    assert "OK: 0 commit(s)" not in combined
    # And it must not leak the address it refused to scan.
    assert PERSONAL_DOMAIN not in combined


@posix_only
def test_step_body_scans_the_new_branch_range_against_the_base_tip(tmp_path):
    """A new branch that DOES share history is scanned from the base tip.

    The fallback resolves ``origin/main``'s tip, so the range is the commits the
    branch adds -- not the whole history, and not zero commits.
    """
    _remote, clone = _fixture_remote(tmp_path)
    _run(clone, "checkout", "-q", "-b", "feature")
    clean_sha = _commit(clone, "clean feature commit", author=NOREPLY_EMAIL)

    result = _run_step_body(
        clone,
        event="push",
        before="0" * 40,
        after=clean_sha,
        home=tmp_path / "home",
    )

    combined = result.stdout + result.stderr
    assert result.returncode == 0, combined
    assert "OK: 1 commit(s)" in combined, combined
    assert "Commit identity scan range:" in combined


@posix_only
def test_step_body_fails_on_a_personal_commit_in_the_push_range(tmp_path):
    """The ordinary push path: ``before..after`` with a personal author."""
    _remote, clone = _fixture_remote(tmp_path)
    before = _run(clone, "rev-parse", "HEAD").stdout.strip()
    leak_sha = _commit(clone, "leak", author=PERSONAL_EMAIL)

    result = _run_step_body(
        clone,
        event="push",
        before=before,
        after=leak_sha,
        home=tmp_path / "home",
    )

    combined = result.stdout + result.stderr
    assert result.returncode == 1, combined
    assert leak_sha[:12] in combined
    assert PERSONAL_DOMAIN not in combined


@posix_only
def test_step_body_passes_when_the_range_has_no_new_commits(tmp_path):
    """A branch deletion has nothing to scan; that is a pass, said out loud."""
    _remote, clone = _fixture_remote(tmp_path)
    head = _run(clone, "rev-parse", "HEAD").stdout.strip()

    result = _run_step_body(
        clone,
        event="push",
        before=head,
        after=head,
        home=tmp_path / "home",
    )

    combined = result.stdout + result.stderr
    assert result.returncode == 0, combined
    assert "nothing to scan" in combined
    # It must not claim a clean scan of commits it never looked at.
    assert "OK: 0 commit(s)" not in combined


@posix_only
def test_step_body_fails_closed_when_the_base_branch_cannot_be_resolved(tmp_path):
    """No ``origin/main`` at all: refuse to scan rather than scan nothing."""
    _remote, clone = _fixture_remote(tmp_path)
    _run(clone, "checkout", "-q", "--orphan", "orphan")
    _run(clone, "rm", "-rq", "--cached", ".")
    leak_sha = _commit(clone, "leak", author=PERSONAL_EMAIL)
    _run(clone, "update-ref", "-d", "refs/remotes/origin/main")

    result = _run_step_body(
        clone,
        event="push",
        before="0" * 40,
        after=leak_sha,
        home=tmp_path / "home",
    )

    combined = result.stdout + result.stderr
    assert result.returncode == 2, combined
    assert "::error::" in combined
    assert "OK: 0 commit(s)" not in combined


@posix_only
def test_step_body_rejects_an_unreachable_head(tmp_path):
    """A head that is not a commit cannot scope a scan, so it must not pass."""
    _remote, clone = _fixture_remote(tmp_path)

    result = _run_step_body(
        clone,
        event="push",
        before="0" * 40,
        after="1" * 40,
        home=tmp_path / "home",
    )

    combined = result.stdout + result.stderr
    assert result.returncode == 2, combined
    assert "::error::" in combined


# --- Trailers: a personal address in the message body is the same leak ------
# The guard read ``%ae``/``%ce`` only, so a commit whose author *and* committer
# were both the GitHub noreply identity could still publish a personal mailbox
# in a ``Co-authored-by:`` trailer -- and ``git log`` hands the message out
# exactly as it hands out the author. ``scan_public_safety.py --history`` walks
# trees and blobs, never commit messages, so no other gate covered it. These
# tests pin the field the guard was blind to.
#
# The planted address is a fictional free-mail-shaped domain assembled from
# fragments, like every other address in this file, so the tree scanner finds
# no contiguous literal here.

TRAILER_DOMAIN = "fictional" + "-" + "mailbox" + "." + "dev"
TRAILER_EMAIL = "some" + "one" + "@" + TRAILER_DOMAIN
# Dependabot's own sign-off trailer, which is real and must not turn main red.
DEPENDABOT_EMAIL = "support" + "@" + "github" + "." + "com"


def _commit_with_body(repo: Path, message: str, *, author: str = NOREPLY_EMAIL) -> str:
    """Commit a message whose body carries trailers, author/committer both clean.

    This is the reviewer's fixture shape: nothing in ``%ae``/``%ce`` is personal,
    so only a guard that reads the message can see the leak.
    """
    env = _git_env(repo)
    env["GIT_AUTHOR_EMAIL"] = author
    env["GIT_COMMITTER_EMAIL"] = NOREPLY_EMAIL
    (repo / "file.txt").write_text(message + "\n", encoding="utf-8")
    _run(repo, "add", "-A", env=env)
    _run(repo, "commit", "-q", "-m", message, env=env)
    return _run(repo, "rev-parse", "HEAD").stdout.strip()


def test_personal_co_author_trailer_fails_with_a_clean_identity(tmp_path):
    """The reviewer's fixture: noreply author and committer, personal co-author.

    Before this guard read ``%B`` the run exited 0 while ``git log --format=%b``
    handed the address to anyone who cloned.
    """
    repo = _init_repo(tmp_path / "repo")
    sha = _commit_with_body(repo, f"feat: thing\n\nbody text\n\nCo-authored-by: Someone <{TRAILER_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert sha[:12] in result.stdout
    assert "co-authored-by" in result.stdout
    # Masked, and the literal never reaches the log.
    assert "***@" in result.stdout
    assert TRAILER_DOMAIN not in result.stdout + result.stderr
    assert TRAILER_EMAIL not in result.stdout + result.stderr


def test_personal_co_author_trailer_json_is_masked(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\nCo-authored-by: Someone <{TRAILER_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD", "--json")

    assert result.returncode == 1
    payload = json.loads(result.stdout)
    assert payload["ok"] is False
    assert [finding["role"] for finding in payload["findings"]] == ["co-authored-by"]
    assert TRAILER_DOMAIN not in result.stdout
    assert TRAILER_EMAIL not in result.stdout


def test_noreply_co_author_trailer_passes(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\nCo-authored-by: Someone <{NOREPLY_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr
    assert "OK: 1 commit(s)" in result.stdout


@pytest.mark.parametrize(
    "address",
    [NOREPLY_EMAIL, GITHUB_MERGE_EMAIL, AGENT_EMAIL, RESERVED_EMAIL],
    ids=["github-noreply", "github-web-flow", "agent-local", "reserved-test-tld"],
)
def test_accepted_co_author_trailer_identities_pass(tmp_path, address):
    """A trailer is held to the same rule as the identity fields, both ways."""
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\nCo-authored-by: Someone <{address}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr


def test_personal_signed_off_by_trailer_fails(tmp_path):
    """Any ``*-by:`` key is an identity trailer, not just ``Co-authored-by``."""
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\nSigned-off-by: Someone <{TRAILER_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert "signed-off-by" in result.stdout
    assert TRAILER_DOMAIN not in result.stdout + result.stderr


def test_dependabot_sign_off_trailer_passes(tmp_path):
    """The real trailer on six main commits must not turn the gate red.

    ``Signed-off-by: dependabot[bot] <support@github.com>`` is GitHub's bot
    support role address. It is not a ``noreply@`` local part, so it is covered
    by an allow-list entry with a reason -- and a personal mailbox on the same
    domain must still fail.
    """
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"deps: bump\n\nSigned-off-by: dependabot[bot] <{DEPENDABOT_EMAIL}>\n")

    # The fixture repo has no allow list of its own; use the checked-in one,
    # which is what CI runs with.
    result = _guard(repo, "--range", "HEAD~1..HEAD", "--allow-file", str(ROOT / ".commit-identity-allowlist"))

    assert result.returncode == 0, result.stdout + result.stderr
    # The exemption is the address, not the domain.
    guard = _load_guard()
    allowlist, problems = guard.load_allowlist(ROOT / guard.ALLOW_FILE_NAME)
    assert problems == [], problems
    assert guard.is_allowed(DEPENDABOT_EMAIL, allowlist) is True
    assert guard.is_allowed("someone" + "@" + "github" + "." + "com", allowlist) is False


def test_folded_co_author_trailer_is_still_caught(tmp_path):
    """An address wrapped onto a continuation line belongs to the trailer above."""
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\nCo-authored-by: Someone\n <{TRAILER_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert TRAILER_DOMAIN not in result.stdout + result.stderr


def test_uppercase_trailer_key_is_caught(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\nCO-AUTHORED-BY: Someone <{TRAILER_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert "co-authored-by" in result.stdout


def test_one_personal_trailer_among_clean_ones_fails(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(
        repo,
        f"feat: thing\n\nCo-authored-by: A <{NOREPLY_EMAIL}>\nCo-authored-by: B <{TRAILER_EMAIL}>\n",
    )

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    payload = json.loads(_guard(repo, "--range", "HEAD~1..HEAD", "--json").stdout)
    assert len(payload["findings"]) == 1
    assert payload["findings"][0]["role"] == "co-authored-by"


def test_allowlisted_trailer_address_passes(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\nCo-authored-by: Someone <{TRAILER_EMAIL}>\n")
    (repo / ".commit-identity-allowlist").write_text(
        f"# test fixture\n{TRAILER_EMAIL}  fictional placeholder for this test\n",
        encoding="utf-8",
    )

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr


def test_a_body_containing_the_record_separator_does_not_split_the_commit(tmp_path):
    """``-z`` terminates records with NUL, so a body cannot forge a record break.

    With the old newline-terminated ``%x1e`` format a body carrying the record
    separator split one commit into two records, and the second half -- the part
    holding the trailer -- was dropped as a short record.
    """
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\nweird \x1e body\n\nCo-authored-by: Someone <{TRAILER_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert "co-authored-by" in result.stdout


def test_address_in_prose_is_out_of_scope(tmp_path):
    """Only trailers are identity fields; a bare address in prose is not scanned.

    Pinned deliberately: scanning prose would flag quoted output and
    documentation examples, and the card's scope is the trailer field.
    """
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\nContact {TRAILER_EMAIL} for details.\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr


def test_indented_trailer_is_caught(tmp_path):
    """A hand-written trailer is often indented; that must not hide it.

    Git's own ``interpret-trailers`` only reads the last block of a message, but
    a person writing ``Co-authored-by:`` by hand indents it often enough that a
    guard anchored at column 0 would be blind to the shape a careless author
    actually produces. Measured on the merged guard before this test: an
    indented trailer exited 0 while ``git log --format=%b`` printed the address.
    """
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\n  Co-authored-by: Someone <{TRAILER_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert "co-authored-by" in result.stdout
    assert TRAILER_DOMAIN not in result.stdout + result.stderr


def test_tab_indented_trailer_is_caught(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\n\tCo-authored-by: Someone <{TRAILER_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert TRAILER_DOMAIN not in result.stdout + result.stderr


def test_quoted_trailer_stays_out_of_scope(tmp_path):
    """A ``>``-quoted trailer is quoted output, not an identity field.

    The indentation fix must not swallow this: ``>`` is not whitespace, so a
    quoted trailer still does not match the key shape.
    """
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\n> Co-authored-by: Someone <{TRAILER_EMAIL}>\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr


def test_trailer_in_the_subject_does_not_leak_the_address(tmp_path):
    """The subject is echoed in the finding, so it must be masked too.

    ``git commit -m "Co-authored-by: A <a@b.dev>"`` puts the trailer in ``%s``.
    The guard caught it (the message is scanned whole) but printed the subject
    verbatim, so the literal address landed in the public CI log beside a masked
    field -- the exact leak the guard exists to prevent. Measured on the merged
    guard before this test: exit 1, masked field correct, literal in the subject.
    """
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"Co-authored-by: Someone <{TRAILER_EMAIL}>\n\nbody\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert "co-authored-by" in result.stdout
    assert "***@" in result.stdout
    # The whole point: the literal must not survive anywhere in the output.
    assert TRAILER_DOMAIN not in result.stdout + result.stderr
    assert TRAILER_EMAIL not in result.stdout + result.stderr


def test_trailer_in_the_subject_json_does_not_leak_the_address(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"Co-authored-by: Someone <{TRAILER_EMAIL}>\n\nbody\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD", "--json")

    assert result.returncode == 1
    payload = json.loads(result.stdout)
    assert payload["ok"] is False
    assert TRAILER_DOMAIN not in result.stdout
    assert TRAILER_EMAIL not in result.stdout
    # The subject survives as words, so the finding is still actionable.
    assert "Co-authored-by" in payload["findings"][0]["subject"]


def test_mask_addresses_in_text_masks_only_addresses():
    """The subject masker rewrites addresses and leaves the words alone."""
    guard = _load_guard()

    masked = guard.mask_addresses_in_text(f"feat: mail {TRAILER_EMAIL} about it.")

    assert TRAILER_EMAIL not in masked
    assert TRAILER_DOMAIN not in masked
    assert masked.startswith("feat: mail s***@f***.dev about it.")
    # A subject with no address is untouched.
    assert guard.mask_addresses_in_text("feat: nothing to see") == "feat: nothing to see"


@pytest.mark.parametrize(
    ("message", "expected"),
    [
        (f"Co-authored-by: A <{TRAILER_EMAIL}>", (("co-authored-by", TRAILER_EMAIL),)),
        (f"co-authored-by:A <{TRAILER_EMAIL}>", (("co-authored-by", TRAILER_EMAIL),)),
        (f"Co-authored-by : A <{TRAILER_EMAIL}>", (("co-authored-by", TRAILER_EMAIL),)),
        (f"Signed-off-by: A <{TRAILER_EMAIL}>", (("signed-off-by", TRAILER_EMAIL),)),
        (f"Reviewed-by: A <{TRAILER_EMAIL}>", (("reviewed-by", TRAILER_EMAIL),)),
        (f"Co-authored-by: A\n <{TRAILER_EMAIL}>", (("co-authored-by", TRAILER_EMAIL),)),
        (
            f"Co-authored-by: A <{TRAILER_EMAIL}>\nCo-authored-by: A <{TRAILER_EMAIL}>",
            (("co-authored-by", TRAILER_EMAIL),),
        ),
        (f"Co-authored-by: A <{TRAILER_EMAIL}>.", (("co-authored-by", TRAILER_EMAIL),)),
        (
            f"Co-authored-by: A <{NOREPLY_EMAIL}>\nCo-authored-by: B <{TRAILER_EMAIL}>",
            (("co-authored-by", NOREPLY_EMAIL), ("co-authored-by", TRAILER_EMAIL)),
        ),
        # Not trailers: prose, a non-`-by` key, and a bare address.
        (f"Contact {TRAILER_EMAIL} for details.", ()),
        (f"Fixes: {TRAILER_EMAIL}", ()),
        ("Co-authored-by: Someone", ()),
        ("", ()),
    ],
    ids=[
        "canonical",
        "no-space-after-colon",
        "space-before-colon",
        "signed-off-by",
        "reviewed-by",
        "folded",
        "duplicate-collapsed",
        "trailing-period",
        "two-addresses",
        "prose",
        "non-by-key",
        "no-address",
        "empty",
    ],
)
def test_extract_trailer_addresses(message, expected):
    guard = _load_guard()

    assert guard.extract_trailer_addresses(message) == expected


def test_checked_in_allowlist_covers_every_trailer_on_main():
    """No trailer address in main's history may be personal, or every PR goes red.

    The guard runs on a PR range, so an address already on ``main`` that it
    rejects turns every later branch red. This walks the real history and
    asserts the allow list covers every trailer address it finds -- the same
    regression ``test_checked_in_allowlist_clears_real_main_history`` pins for
    the identity fields.
    """
    guard = _load_guard()
    allowlist, problems = guard.load_allowlist(ROOT / guard.ALLOW_FILE_NAME)
    assert problems == [], problems

    shallow = subprocess.run(
        ["git", "-C", str(ROOT), "rev-parse", "--is-shallow-repository"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    if shallow == "true":
        # ci.yml checks out with the default depth, so a shallow clone sees one
        # commit and this walk would pass while proving nothing. Say so instead
        # of reporting a green check over a single commit.
        pytest.skip("shallow clone: the full history is not present to walk")

    raw = subprocess.run(
        ["git", "-C", str(ROOT), "log", "-z", "--format=%H%x1f%B", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    personal: list[tuple[str, str]] = []
    for record in raw.split("\0"):
        record = record.strip("\n")
        if not record:
            continue
        sha, _, message = record.partition("\x1f")
        for key, address in guard.extract_trailer_addresses(message):
            if not guard.is_allowed(address, allowlist):
                personal.append((sha[:12], key))
    assert personal == [], f"trailer address(es) on main are not covered by the allow list: {personal}"


# --- The guard's own source must not carry a real address ------------------
# The card that added this guard requires the script itself to be clean: a
# personal-domain address in the source is the exact artifact the guard exists
# to keep out of the repo, and it only stayed green because the checked-in
# denylist happens not to list that domain. The docstring used to demonstrate
# masking with a free-mail address the guard itself classifies as personal.
# Assembled from fragments, like every other planted address in this file, so
# this assertion does not reintroduce the literal it forbids.


def test_guard_source_carries_no_real_address_literal():
    """Every address-shaped literal in the guard's source must be one it accepts.

    A blanket "no ``local@domain.tld`` anywhere" rule is wrong: the guard has to
    name ``noreply@github.com`` and the ``users.noreply.github.com`` suffix to
    classify them. The property that actually matters is that the source never
    carries an address the guard itself would reject -- that is what the
    docstring used to do, demonstrating masking with a free-mail address.
    """
    guard = _load_guard()
    source = SCRIPT.read_text(encoding="utf-8")

    literals = re.findall(r"[\w.%+-]+@[\w-]+(?:\.[\w-]+)+", source)
    assert literals, "the guard must name the identities it accepts"
    rejected = [address for address in literals if not guard.is_allowed(address)]
    assert rejected == [], f"the guard's own source carries personal address(es): {rejected}"

    # ...and specifically not the free-mail domain that leaked.
    assert "@" + PERSONAL_DOMAIN not in source
    assert PERSONAL_DOMAIN not in source
    # The masking example it does carry is a reserved documentation name.
    assert RESERVED_EMAIL in source
    assert "s***@e***.test" in source


# --- Message bodies and display names -------------------------------------
# The audit found the owner's hostname and local home path in commit message
# bodies and the two-character nickname in 91 author display names. Both publish
# exactly as loudly as the address does, and neither was scanned before.
DENY_TOKEN = "zzqq" + "-denied"
DENY_SHA = "sha256:" + __import__("hashlib").sha256(DENY_TOKEN.encode()).hexdigest()


def _commit_with_body(repo: Path, message: str, *, author: str = NOREPLY_EMAIL) -> str:
    env = _git_env(repo)
    env["GIT_AUTHOR_EMAIL"] = author
    env["GIT_COMMITTER_EMAIL"] = NOREPLY_EMAIL
    (repo / "file.txt").write_text(f"{message}\n", encoding="utf-8")
    _run(repo, "add", "-A", env=env)
    _run(repo, "commit", "-q", "-m", message, env=env)
    return _run(repo, "rev-parse", "HEAD").stdout.strip()


def _guard_with_denylist(repo: Path, *args: str, sha: str | None = None) -> subprocess.CompletedProcess[str]:
    env = _git_env(repo)
    env["XPST_PUBLIC_SAFETY_DENYLIST"] = DENY_TOKEN
    if sha:
        env["XPST_PUBLIC_SAFETY_DENYLIST_SHA256"] = sha
    return subprocess.run(
        [sys.executable, str(SCRIPT), "--repo", str(repo), *args],
        capture_output=True,
        text=True,
        check=False,
        env=env,
    )


def test_home_path_in_a_commit_body_fails(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, "feat: thing\n\ninstalled into /home/" + "zzqquser" + "/.venvs/xpst\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert "body" in result.stdout


def test_home_path_placeholder_in_a_body_passes(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, "docs: thing\n\nlives at /home/user/.venvs and /home/<user>/x\n")

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr


def test_denylisted_token_in_a_commit_body_fails(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\npassed on {DENY_TOKEN} today\n")

    result = _guard_with_denylist(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert DENY_TOKEN not in result.stdout


def test_hashed_denylisted_token_in_a_commit_body_fails(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, f"feat: thing\n\npassed on {DENY_TOKEN} today\n")

    result = _guard_with_denylist(repo, "--range", "HEAD~1..HEAD", sha=DENY_SHA)

    assert result.returncode == 1, result.stdout + result.stderr
    assert DENY_TOKEN not in result.stdout


def test_denylisted_author_display_name_fails(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    env = _git_env(repo)
    env["GIT_AUTHOR_NAME"] = DENY_TOKEN
    env["GIT_AUTHOR_EMAIL"] = NOREPLY_EMAIL
    env["GIT_COMMITTER_EMAIL"] = NOREPLY_EMAIL
    (repo / "file.txt").write_text("x\n", encoding="utf-8")
    _run(repo, "add", "-A", env=env)
    _run(repo, "commit", "-q", "-m", "feat: thing", env=env)

    result = _guard_with_denylist(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert "author-name" in result.stdout
    assert DENY_TOKEN not in result.stdout


def test_hashed_denylisted_author_display_name_fails(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    env = _git_env(repo)
    env["GIT_AUTHOR_NAME"] = DENY_TOKEN
    env["GIT_AUTHOR_EMAIL"] = NOREPLY_EMAIL
    env["GIT_COMMITTER_EMAIL"] = NOREPLY_EMAIL
    (repo / "file.txt").write_text("x\n", encoding="utf-8")
    _run(repo, "add", "-A", env=env)
    _run(repo, "commit", "-q", "-m", "feat: thing", env=env)

    result = _guard_with_denylist(repo, "--range", "HEAD~1..HEAD", sha=DENY_SHA)

    assert result.returncode == 1, result.stdout + result.stderr
    assert "author-name" in result.stdout


def test_clean_display_name_passes(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, "feat: thing\n\nno identifiers here\n")

    result = _guard_with_denylist(repo, "--range", "HEAD~1..HEAD", sha=DENY_SHA)

    assert result.returncode == 0, result.stdout + result.stderr


def test_product_org_display_name_is_not_a_finding(tmp_path):
    """The public GitHub org is a D-2 product identifier, not a person.

    ``tysais`` is a plaintext deny-list entry (it is the org name), and the
    ``allow:`` lines exempt the product strings it appears in. A display name of
    ``TysAIs`` must therefore pass while the same token in prose still fires.
    """
    repo = _init_repo(tmp_path / "repo")
    env = _git_env(repo)
    env["GIT_AUTHOR_NAME"] = "Tys" + "AIs"
    env["GIT_AUTHOR_EMAIL"] = NOREPLY_EMAIL
    env["GIT_COMMITTER_EMAIL"] = NOREPLY_EMAIL
    (repo / "file.txt").write_text("x\n", encoding="utf-8")
    _run(repo, "add", "-A", env=env)
    _run(repo, "commit", "-q", "-m", "feat: thing", env=env)

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 0, result.stdout + result.stderr


def test_json_payload_reports_the_denylist_sizes(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    _commit_with_body(repo, "feat: thing\n\nclean body\n")

    result = _guard_with_denylist(repo, "--range", "HEAD~1..HEAD", sha=DENY_SHA, *["--json"])

    payload = json.loads(result.stdout)
    assert payload["ok"] is True
    assert payload["denylist_tokens"] >= 1
    assert payload["denylist_sha256_entries"] >= 1


def test_allow_name_exempts_only_the_exact_display_name(tmp_path):
    """`allow-name:` is an exact display-name exemption, not a token exemption.

    The public GitHub org commits as ``TysAIs``; that is the project's identity
    (D-2), so it must pass as an author name. The same token in a message body
    must still fire, or the exemption would be a blanket bypass.
    """
    repo = _init_repo(tmp_path / "repo")
    # The guard reads the deny list from the repository under test, so the
    # fixture needs the real one to exercise the real `allow-name:` line.
    (repo / ".public-safety-denylist").write_text(
        (ROOT / ".public-safety-denylist").read_text(encoding="utf-8"), encoding="utf-8"
    )
    env = _git_env(repo)
    env["GIT_AUTHOR_NAME"] = "Tys" + "AIs"
    env["GIT_AUTHOR_EMAIL"] = NOREPLY_EMAIL
    env["GIT_COMMITTER_EMAIL"] = NOREPLY_EMAIL
    (repo / "file.txt").write_text("x\n", encoding="utf-8")
    _run(repo, "add", "-A", env=env)
    _run(repo, "commit", "-q", "-m", "feat: thing\n\nmaintained by " + "Tys" + "AIs and others\n", env=env)

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert "body" in result.stdout
    assert "author-name" not in result.stdout


def test_allow_name_does_not_exempt_a_near_miss(tmp_path):
    repo = _init_repo(tmp_path / "repo")
    (repo / ".public-safety-denylist").write_text(
        (ROOT / ".public-safety-denylist").read_text(encoding="utf-8"), encoding="utf-8"
    )
    env = _git_env(repo)
    env["GIT_AUTHOR_NAME"] = "Tys" + "AIs Bot"
    env["GIT_AUTHOR_EMAIL"] = NOREPLY_EMAIL
    env["GIT_COMMITTER_EMAIL"] = NOREPLY_EMAIL
    (repo / "file.txt").write_text("x\n", encoding="utf-8")
    _run(repo, "add", "-A", env=env)
    _run(repo, "commit", "-q", "-m", "feat: thing", env=env)

    result = _guard(repo, "--range", "HEAD~1..HEAD")

    assert result.returncode == 1, result.stdout + result.stderr
    assert "author-name" in result.stdout
