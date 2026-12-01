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
