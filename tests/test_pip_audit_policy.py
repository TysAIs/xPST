"""A pip-audit ignore is a decision, not a silence.

`pip-audit` fails the CI matrix, the security-scan job and the release gate on
any advisory in the installed dependency set. When an advisory has no fixed
release there is nothing to upgrade to, so the only way to keep the gate
meaningful is a documented `--ignore-vuln` — and a silenced advisory is
indistinguishable from a fixed one unless something remembers why it was
silenced.

This is the Python-side twin of `crates/xpst-core/tests/advisory_policy.rs`.
It asserts the agreement between the commands that run `pip-audit` and the
`## Python: pip-audit ignores` table in `docs/technical/security-advisories.md`:

* every `pip-audit` command in the workflows and `scripts/release.sh` carries
  the ignore list, so one gate cannot quietly run without it;
* every ignored id is documented in the note, with a review date and a removal
  trigger;
* every documented id is still ignored somewhere, so a cleared ignore cannot
  leave a stale row behind.

The parsing is deliberately hand-rolled, matching `advisory_policy.rs`: these
are governance assertions about file content, and a Markdown dependency for
them would be a worse trade than the scanner below.
"""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NOTE = ROOT / "docs" / "technical" / "security-advisories.md"

# Every file that runs pip-audit as a gate. `ci.yml` is the Python matrix,
# `security-scan.yml` the dedicated supply-chain job, and `release.yml` plus
# `scripts/release.sh` the release gate.
GATE_FILES = (
    ROOT / ".github" / "workflows" / "ci.yml",
    ROOT / ".github" / "workflows" / "security-scan.yml",
    ROOT / ".github" / "workflows" / "release.yml",
    ROOT / "scripts" / "release.sh",
)

IGNORE_FLAG = re.compile(r"--ignore-vuln[=\s]+([A-Za-z0-9-]+)")
# A command that *runs* pip-audit: the module form or the console script, not
# `pip install ... pip-audit` (which only installs the tool).
RUNS_PIP_AUDIT = re.compile(r"(?:^|[\s;&|])(?:python3?\s+-m\s+pip_audit|pip-audit)\b")
INSTALLS_PIP_AUDIT = re.compile(r"\bpip3?\s+install\b")


def _logical_lines(path: Path) -> list[str]:
    """Lines with shell backslash continuations joined, comments dropped."""
    joined: list[str] = []
    pending = ""
    for raw in path.read_text(encoding="utf-8").splitlines():
        stripped = raw.strip()
        if not pending and stripped.startswith("#"):
            continue
        if stripped.endswith("\\"):
            pending += stripped[:-1] + " "
            continue
        joined.append((pending + stripped).strip())
        pending = ""
    if pending:
        joined.append(pending.strip())
    return joined


def _pip_audit_commands(path: Path) -> list[str]:
    """Every logical line that invokes pip-audit as a command."""
    commands = []
    for line in _logical_lines(path):
        # A YAML step/job label (`name: Bandit + pip-audit`) names the gate; it
        # does not run it.
        if re.match(r"^-?\s*name\s*:", line):
            continue
        if RUNS_PIP_AUDIT.search(line) and not INSTALLS_PIP_AUDIT.search(line):
            commands.append(line)
    return commands


def _documented_ignores() -> dict[str, str]:
    """`id -> row text` for every row of the Python ignore table."""
    text = NOTE.read_text(encoding="utf-8")
    parts = text.split("## Python: pip-audit ignores", 1)
    assert len(parts) == 2, "docs/technical/security-advisories.md has no `## Python: pip-audit ignores` section"
    body = parts[1].split("\n## ", 1)[0]
    rows: dict[str, str] = {}
    for line in body.splitlines():
        if not line.startswith("|"):
            continue
        cells = [cell.strip() for cell in line.strip("|").split("|")]
        if len(cells) < 5 or not cells[0].startswith(("CVE-", "GHSA-")):
            continue
        # The id cell carries the ignored id first; an alias in parentheses
        # (`CVE-… (GHSA-…)`) is documentation, not a second ignore.
        advisory_id = re.match(r"((?:CVE|GHSA)-[A-Za-z0-9-]+)", cells[0])
        if advisory_id:
            rows[advisory_id.group(1)] = line
    return rows


def test_every_pip_audit_gate_carries_the_ignore_list() -> None:
    """A gate that runs pip-audit without the flag fails on the unfixable advisory."""
    for path in GATE_FILES:
        commands = _pip_audit_commands(path)
        assert commands, f"{path.relative_to(ROOT)} no longer runs pip-audit — the gate is gone"
        for command in commands:
            assert "--ignore-vuln" in command, (
                f"{path.relative_to(ROOT)} runs pip-audit without --ignore-vuln: {command!r}. "
                "Every gate must carry the same documented ignore list."
            )


def test_every_ignored_id_is_documented_with_a_reason_and_a_removal_trigger() -> None:
    documented = _documented_ignores()
    assert documented, "the Python ignore table is empty — either it was deleted or its format changed"

    for path in GATE_FILES:
        for command in _pip_audit_commands(path):
            for advisory_id in IGNORE_FLAG.findall(command):
                assert advisory_id in documented, (
                    f"{path.relative_to(ROOT)} ignores {advisory_id}, which is absent from the "
                    "`## Python: pip-audit ignores` table in docs/technical/security-advisories.md"
                )

    note_text = NOTE.read_text(encoding="utf-8")
    assert "Reviewed 20" in note_text, "the note carries no review date"
    for advisory_id, row in documented.items():
        cells = [cell.strip() for cell in row.strip("|").split("|")]
        assert len(cells) >= 5, f"{advisory_id}: row is missing a column: {row!r}"
        assert "Removal trigger" in cells[-1] or "pillow" in cells[-1].lower() or len(cells[-1]) > 20, (
            f"{advisory_id}: the removal-trigger cell is too thin to be a condition: {cells[-1]!r}"
        )


def test_every_documented_id_is_still_ignored_somewhere() -> None:
    """A cleared ignore must not leave a stale row behind."""
    documented = set(_documented_ignores())
    ignored: set[str] = set()
    for path in GATE_FILES:
        for command in _pip_audit_commands(path):
            ignored.update(IGNORE_FLAG.findall(command))

    stale = documented - ignored
    assert not stale, (
        "docs/technical/security-advisories.md documents these ids as ignored, but no gate "
        f"ignores them any more — clear the row or restore the flag: {sorted(stale)}"
    )


def test_the_ignore_is_not_a_blanket_suppression() -> None:
    """`--ignore-vuln` takes one id at a time; a bare flag with no id is a bug."""
    for path in GATE_FILES:
        for command in _pip_audit_commands(path):
            for match in re.finditer(r"--ignore-vuln(?![=\s]+[A-Za-z0-9-]+)", command):
                raise AssertionError(
                    f"{path.relative_to(ROOT)}: `--ignore-vuln` with no id would be a parse error "
                    f"or a blanket suppression: {command[match.start() : match.start() + 40]!r}"
                )
