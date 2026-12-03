#!/usr/bin/env python3
"""Fail when a commit in a range carries a personal email in its identity or trailers.

Why this exists
---------------
``scripts/scan_public_safety.py`` scans *file content*. Nothing in CI looked at
commit metadata, so a commit whose author and committer were a personal mailbox
shipped to the public ``main`` branch and stayed there: ``git log`` hands the
address to anyone who clones, and it is harvestable forever. This guard closes
that hole for every *new* commit.

Commit metadata is more than ``%ae``/``%ce``
-------------------------------------------
A commit message can name a mailbox in a ``Co-authored-by:`` trailer (or
``Signed-off-by:``, ``Reviewed-by:``, ``Acked-by:``, ``Reported-by:`` -- any
``*-by:`` key), and ``git log`` publishes the message exactly as it publishes
the author. A commit whose author *and* committer are both the GitHub noreply
identity can therefore still hand a scraper a personal address through its
body, and every other gate in the repo is blind to it: the file scanners walk
trees and blobs, never commit messages. So the guard reads the full message
(``%B``) and runs every address in a ``*-by:`` trailer through the same
classification as the identity fields. A folded continuation line belongs to
the trailer above it and is scanned with it.

Scope is deliberately a range, never the whole history
-----------------------------------------------------
The leak that motivated this guard is already in ``main``'s history. A guard
that walked all of history would fail on it forever and block every pull
request, so the caller names the range under test (``base..head`` for a pull
request, ``before..sha`` for a push). The existing commit is a human decision
(a history rewrite), not something a CI gate can fix.

What counts as personal
-----------------------
An address is accepted when it is one of:

* ``*@users.noreply.github.com`` -- GitHub's per-account noreply form, which is
  what every contributor should be using;
* ``noreply@github.com`` -- the identity GitHub itself commits merges with;
* ``*@*.local`` -- the agent-local identities this project's automation uses
  (``swe@xpst.local``, ``bot@xpst.local``); a ``.local`` name is not routable;
* a reserved documentation name (RFC 2606 / RFC 6761: ``.test``, ``.invalid``,
  ``.example``, ``.localhost``, ``example.com``/``.org``/``.net``), where no
  mailbox can exist, so an address there cannot identify a person;
* an address listed in ``.commit-identity-allowlist`` **with a reason**.

Everything else fails the run.

Privacy of the output
---------------------
Findings never echo the address. A finding carries the commit sha, which field
of the commit it was (``author``, ``committer``, or the trailer key such as
``co-authored-by``) and a masked form such as ``t***@g***.com`` -- enough for
the author to find and fix the commit, useless to a scraper reading a public CI
log.

The subject is masked too, and that is not decoration. A commit whose *subject*
is the trailer (``git commit -m "Co-authored-by: A <someone@example.test>"``)
puts the address in ``%s``, and a finding that echoed the subject verbatim would
print the literal into the very log this guard exists to keep clean -- the masked
field beside it would be theatre. Every address-shaped token in the subject is
masked before it is reported, in both the text and the JSON payload.

Exit codes
----------
``0`` clean, ``1`` at least one personal identity, ``2`` the range could not be
resolved, names zero commits, or the allow list is malformed (a usage error, not
a finding).

A zero-commit range is a usage error on purpose. ``..HEAD`` (what an unset base
variable produces) and ``HEAD..HEAD`` both make ``git rev-list`` exit 0 with no
output, so a guard that trusted the exit status would print ``OK: 0 commit(s)``
and pass while checking nothing. A caller with a legitimately empty range -- a
branch deletion, a manual dispatch on the default branch -- must say so itself
instead of leaning on this script to bless an empty scan.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:  # pragma: no cover - typing only (runtime uses postponed evaluation)
    from collections.abc import Iterable, Sequence

ROOT = Path(__file__).resolve().parents[1]
ALLOW_FILE_NAME = ".commit-identity-allowlist"

# GitHub's per-account noreply addresses. The numeric prefix form
# (``137817957+TysAIs@users.noreply.github.com``) and the plain form
# (``TysAIs@users.noreply.github.com``) both end in this domain.
NOREPLY_DOMAIN_SUFFIXES: tuple[str, ...] = ("users.noreply.github.com",)
# The identity GitHub's own web-flow commits merges with.
NOREPLY_EXACT: frozenset[str] = frozenset({"noreply@github.com"})
# A ``noreply@`` local part is a role address by construction: it names no
# mailbox and no person, whatever the domain. This is the shape a project uses
# for its own domain (``noreply@<project>.dev``) and the shape GitHub uses for
# its web-flow commits, so accepting it removes a whole class of false positive
# without accepting a single personal address. A personal mailbox is never
# ``noreply@``.
NOREPLY_LOCAL_PARTS: frozenset[str] = frozenset({"noreply", "no-reply", "noreply+github"})
# Agent-local identities: a ``.local`` name is not routable on the public
# internet, so it cannot be somebody's mailbox.
LOCAL_DOMAIN_SUFFIX = ".local"
# RFC 2606 / RFC 6761 reserved names. No mailbox can exist there. Same set
# ``scripts/scan_public_safety.py`` already trusts for its ``personal_email``
# category, so the two gates agree about what a placeholder is.
RESERVED_TLDS: frozenset[str] = frozenset({"test", "invalid", "example", "localhost"})
RESERVED_DOMAINS: frozenset[str] = frozenset({"example.com", "example.org", "example.net"})

# Field separator for ``git log``: it cannot occur in an email address, and a
# subject line cannot contain it either. ``-z`` terminates each record with NUL
# instead of a newline, so a message body that contains the old record separator
# cannot split a commit in two.
_FIELD_SEP = "\x1f"

# A trailer key is ``<word>-by:`` at the start of a line (``Co-authored-by:``,
# ``Signed-off-by:``, ``Reviewed-by:``, ``Acked-by:``, ``Reported-by:`` ...).
# Git's own trailer syntax allows any ``<token>-by`` key, so matching the shape
# rather than a fixed list means a new trailer convention is covered the day it
# is used, not the day somebody remembers to add it here.
#
# Leading whitespace is allowed on purpose. Git's ``interpret-trailers`` only
# recognises a trailer in the last block of the message, but a person writing a
# trailer by hand indents it often enough that a guard which skipped indented
# lines would be blind to exactly the shape a careless author produces. A
# quoted trailer (``> Co-authored-by: ...``) is still out of scope: the ``>``
# is not whitespace, so it does not match.
_TRAILER_KEY_RE = re.compile(
    r"^[ \t]*(?P<key>[A-Za-z][A-Za-z0-9-]*-by)[ \t]*:[ \t]*(?P<value>.*)$",
    re.IGNORECASE,
)
# An address inside a trailer value. Deliberately permissive about the local
# part (``+``, ``.``, ``_``, ``%``, ``-``) and about the domain, because the
# classifier -- not the regex -- decides what is personal.
_ADDRESS_RE = re.compile(r"[^\s<>()\[\],;:\"']+@[^\s<>()\[\],;:\"']+")
# A folded continuation line: indented, and not itself a new trailer key.
_CONTINUATION_RE = re.compile(r"^[ \t]+\S")


class RangeError(RuntimeError):
    """The requested commit range could not be resolved."""


@dataclass(frozen=True)
class CommitIdentity:
    """One commit's identity fields, as git reports them."""

    sha: str
    author_email: str
    committer_email: str
    subject: str
    # ``(trailer_key, address)`` for every address in a ``*-by:`` trailer of the
    # full message. Empty for the overwhelming majority of commits.
    trailer_addresses: tuple[tuple[str, str], ...] = ()


@dataclass(frozen=True)
class Finding:
    """A personal address in one field of one commit. Never carries the address."""

    sha: str
    role: str  # "author", "committer", or a trailer key such as "co-authored-by"
    masked: str
    subject: str

    def to_dict(self) -> dict[str, str]:
        return {"sha": self.sha, "role": self.role, "masked": self.masked, "subject": self.subject}


# --- Address classification ------------------------------------------------


def _split(address: str) -> tuple[str, str]:
    """Return ``(local_part, domain)``; the domain is empty for a malformed value."""
    local, sep, domain = address.rpartition("@")
    return (local, domain) if sep else (address, "")


def mask_address(address: str) -> str:
    """Mask an address so a public log cannot be scraped for it.

    Keeps the first character of the local part and of the domain's first label
    plus the trailing labels, so ``someone@example.test`` becomes ``s***@e***.test``.
    The full address and the bare domain never survive.
    """
    local, domain = _split(address)
    if not domain:
        return "***"
    labels = domain.split(".")
    head = f"{labels[0][:1]}***" if labels[0] else "***"
    tail = ".".join(labels[1:])
    masked_domain = f"{head}.{tail}" if tail else head
    return f"{local[:1]}***@{masked_domain}"


def mask_addresses_in_text(text: str) -> str:
    """Mask every address-shaped token in free text, leaving the rest alone.

    A finding carries the commit subject so its author can find the commit, and
    a subject is free text: ``git commit -m "Co-authored-by: A <someone@example.test>"``
    makes the *subject* the trailer, so echoing it verbatim would print the
    literal address into the public CI log the guard exists to keep clean. The
    masked field beside it would then be decoration.

    Only address-shaped tokens are rewritten -- the subject's words survive, so
    the finding is still actionable -- and the replacement is
    :func:`mask_address`, the same masking the identity fields get.
    """

    def _replace(match: re.Match[str]) -> str:
        token = match.group(0)
        # Trailing sentence punctuation is not part of the address.
        stripped = token.rstrip(".")
        suffix = token[len(stripped) :]
        return mask_address(stripped) + suffix

    return _ADDRESS_RE.sub(_replace, text)


def _tld(domain: str) -> str:
    """Return the last label, so a bare ``test`` is its own TLD.

    A dotless domain is not a valid public host, but ``test``/``invalid``/
    ``localhost`` are single-label reserved names (RFC 6761) and ``x@test`` is a
    legitimate placeholder. Returning ``""`` for a dotless domain would reject
    it, so the last label is the right answer either way.
    """
    return domain.rsplit(".", 1)[-1]


def is_allowed(address: str, allowlist: Iterable[str] = ()) -> bool:
    """True when the address is a noreply, agent-local, reserved or allow-listed one."""
    normalised = address.strip().lower()
    if not normalised:
        return False
    if normalised in {entry.lower() for entry in allowlist}:
        return True
    if normalised in NOREPLY_EXACT:
        return True
    _local, domain = _split(normalised)
    if not domain:
        return False
    if _local in NOREPLY_LOCAL_PARTS:
        return True
    if any(domain == suffix or domain.endswith("." + suffix) for suffix in NOREPLY_DOMAIN_SUFFIXES):
        return True
    if domain == LOCAL_DOMAIN_SUFFIX.lstrip(".") or domain.endswith(LOCAL_DOMAIN_SUFFIX):
        return True
    return domain in RESERVED_DOMAINS or _tld(domain) in RESERVED_TLDS


# --- Allow list ------------------------------------------------------------


def load_allowlist(path: Path) -> tuple[dict[str, str], list[str]]:
    """Parse the allow file into ``{address: reason}`` plus a list of problems.

    Format: one ``address  reason`` per line, whitespace separated, ``#`` starts
    a whole-line comment. An entry without a reason is a problem, not an entry:
    an unexplained exemption is how an allow list rots into a blanket bypass.
    """
    entries: dict[str, str] = {}
    problems: list[str] = []
    if not path.exists():
        return entries, problems
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        address = parts[0].lower()
        reason = parts[1].strip() if len(parts) > 1 else ""
        if not reason:
            problems.append(
                f"{path.name}:{lineno}: allow entry {mask_address(address)} has no reason "
                "(write `<address>  <why this address is not personal>`)"
            )
            continue
        entries[address] = reason
    return entries, problems


# --- Trailers --------------------------------------------------------------


def extract_trailer_addresses(message: str) -> tuple[tuple[str, str], ...]:
    """Return ``(key, address)`` for every address in a ``*-by:`` trailer.

    Only trailer lines are read, not the whole body: a bare address in prose is
    a different (and much rarer) leak, and scanning prose would flag quoted
    output and documentation examples that are not identities at all. A trailer
    is the field git itself treats as an identity, so it is the field that has
    to be held to the identity rule.

    A folded continuation line (indented, not a new key) belongs to the trailer
    above it, so an address wrapped onto the next line is still caught. Keys are
    lower-cased for the finding, and duplicates are collapsed so one trailer
    repeated in a message is one finding.
    """
    found: list[tuple[str, str]] = []
    current_key: str | None = None
    for line in message.splitlines():
        match = _TRAILER_KEY_RE.match(line)
        if match:
            current_key = match.group("key").lower()
            value = match.group("value")
        elif current_key is not None and _CONTINUATION_RE.match(line):
            value = line
        else:
            # A blank line or ordinary prose ends the trailer block.
            current_key = None
            continue
        key = current_key
        if key is None:  # pragma: no cover - unreachable, keeps the type honest
            continue
        for address in _ADDRESS_RE.findall(value):
            found.append((key, address.strip().rstrip(".")))
    # Preserve order, drop exact duplicates.
    return tuple(dict.fromkeys(found))


# --- Git -------------------------------------------------------------------


def _git(repo: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(repo), *args],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise RangeError(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout


def resolve_range(repo: Path, rev_range: str) -> str:
    """Return the range as given once git confirms it resolves to at least one commit.

    Two failure shapes are rejected here rather than left to the caller:

    * an empty endpoint -- ``..HEAD``, ``HEAD..``, ``..`` -- which is what an
      unset shell variable produces, and which git happily resolves;
    * a range that resolves to zero commits, which ``git rev-list`` reports with
      exit 0 and no output.

    Either one would otherwise reach the scanner as an empty commit list and be
    reported as ``OK: 0 commit(s)``: a guard that passes while checking nothing.
    """
    base, sep, head = rev_range.partition("..")
    if not sep:
        raise RangeError(f"range {rev_range!r} is not of the form <base>..<head>")
    if not base.strip() or not head.strip():
        raise RangeError(
            f"range {rev_range!r} has an empty endpoint; pass an explicit <base>..<head> "
            "(an unset base variable is the usual cause)"
        )
    commits = _git(repo, "rev-list", rev_range).split()
    if not commits:
        raise RangeError(f"range {rev_range!r} resolves to zero commits; nothing would be scanned")
    return rev_range


def read_commits(repo: Path, rev_range: str) -> list[CommitIdentity]:
    """Read every commit in ``rev_range``, oldest first.

    ``%B`` is the raw message: subject, body and trailers. It is read because a
    ``Co-authored-by:`` trailer publishes an address exactly as the author field
    does, and nothing else in the repo looks at commit messages. ``-z`` ends
    each record with NUL rather than a newline, so a body containing the record
    separator cannot split one commit into two.
    """
    fmt = _FIELD_SEP.join(["%H", "%ae", "%ce", "%s", "%B"])
    raw = _git(repo, "log", "-z", "--reverse", f"--format={fmt}", rev_range)
    commits: list[CommitIdentity] = []
    for record in raw.split("\0"):
        record = record.strip("\n")
        if not record:
            continue
        fields = record.split(_FIELD_SEP)
        if len(fields) < 5:
            continue
        sha, author_email, committer_email, subject = fields[0], fields[1], fields[2], fields[3]
        message = _FIELD_SEP.join(fields[4:])
        commits.append(
            CommitIdentity(
                sha=sha.strip(),
                author_email=author_email.strip(),
                committer_email=committer_email.strip(),
                subject=subject.strip(),
                trailer_addresses=extract_trailer_addresses(message),
            )
        )
    return commits


def find_personal_identities(
    commits: Sequence[CommitIdentity],
    allowlist: Iterable[str] = (),
) -> list[Finding]:
    """Return one finding per personal address in an identity field or a trailer."""
    allowed = list(allowlist)
    findings: list[Finding] = []
    for commit in commits:
        fields: list[tuple[str, str]] = [
            ("author", commit.author_email),
            ("committer", commit.committer_email),
            *commit.trailer_addresses,
        ]
        for role, address in fields:
            if is_allowed(address, allowed):
                continue
            findings.append(
                Finding(
                    sha=commit.sha,
                    role=role,
                    masked=mask_address(address),
                    # The subject is free text and may itself be the trailer, so
                    # it is masked before it reaches the log.
                    subject=mask_addresses_in_text(commit.subject),
                )
            )
    return findings


# --- CLI -------------------------------------------------------------------


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Fail when a commit in a range carries a personal author or committer email",
    )
    parser.add_argument(
        "--range",
        dest="rev_range",
        help="git revision range to scan, e.g. origin/main..HEAD or <before>..<sha>",
    )
    parser.add_argument("--base", help="base revision (alternative to --range)")
    parser.add_argument("--head", help="head revision (alternative to --range)")
    parser.add_argument("--repo", type=Path, default=ROOT, help="repository to read (default: this checkout)")
    parser.add_argument(
        "--allow-file",
        type=Path,
        help=f"allow list with reasons (default: <repo>/{ALLOW_FILE_NAME})",
    )
    parser.add_argument("--json", action="store_true", help="Print machine-readable JSON")
    parser.add_argument("--no-fail", action="store_true", help="Always exit 0 (report only)")
    return parser


def _resolve_requested_range(args: argparse.Namespace) -> str:
    if args.rev_range and (args.base or args.head):
        raise RangeError("pass either --range or --base/--head, not both")
    if args.rev_range:
        return args.rev_range
    if args.base and args.head:
        return f"{args.base}..{args.head}"
    raise RangeError("no range given: pass --range <base>..<head> or --base/--head")


def main(argv: list[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    repo = args.repo.resolve()
    allow_file = args.allow_file or (repo / ALLOW_FILE_NAME)

    allowlist, problems = load_allowlist(allow_file)
    if problems:
        for problem in problems:
            print(f"::error::{problem}" if args.json is False else problem, file=sys.stderr)
        return 2

    try:
        rev_range = _resolve_requested_range(args)
        resolve_range(repo, rev_range)
        commits = read_commits(repo, rev_range)
    except RangeError as exc:
        print(f"::error::{exc}" if not args.json else str(exc), file=sys.stderr)
        return 2

    findings = find_personal_identities(commits, allowlist)
    payload = {
        "ok": not findings,
        "range": rev_range,
        "commits_scanned": len(commits),
        "allowlist_entries": len(allowlist),
        "findings": [finding.to_dict() for finding in findings],
    }

    if args.json:
        print(json.dumps(payload, indent=2, sort_keys=True))
    else:
        print(f"Commit identity scan: range {rev_range} ({len(commits)} commit(s))")
        for finding in findings:
            print(f"  FAIL {finding.sha[:12]} {finding.role} {finding.masked}  {finding.subject}")
        if findings:
            offenders = len({finding.sha for finding in findings})
            print(
                f"{len(findings)} personal address finding(s) across {offenders} commit(s). "
                "Set `git config user.email` to your GitHub noreply address and amend; "
                "for a trailer, rewrite the message (`git commit --amend`) to use a noreply address."
            )
        else:
            print(f"OK: {len(commits)} commit(s), no personal email in any identity or trailer.")

    if args.no_fail:
        return 0
    return 1 if findings else 0


if __name__ == "__main__":
    raise SystemExit(main())
