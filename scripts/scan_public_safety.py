"""Scan repository files, built artifacts and git history for personal data, secrets and unsafe content.

The scanner has three modes:

* **tree** (default) - scan the publishable working-tree files (``git ls-files``
  tracked + untracked, minus ignored).
* **artifacts** - scan built artifacts: ``.dmg``, ``.zip``/``.whl``, ``.tar.gz``,
  ``.app`` bundles and PyInstaller ``onedir`` directories, by walking their text
  members (and extracting printable strings from executable members).
* **history** - walk every commit and blob reachable from any ref
  (``git rev-list --objects --all`` + ``git cat-file``) and report which
  categories appear in how many commits.

Privacy guarantee: findings never carry the matched value. A finding records the
file (or artifact member), the category/kind and a neutral detail such as an
offset or occurrence count. Nothing that reaches stdout, a JSON report or a
committed file ever contains the matched string.

Categories detected:

``sensitive_file``, ``private_key``, ``aws_access_key``, ``aws_secret_key``,
``gcp_service_account``, ``google_api_key``, ``github_token``, ``api_token``,
``home_path_macos``, ``home_path_linux``, ``home_path_windows``,
``personal_email``, ``phone_number``, ``machine_name``, ``user_name``,
``private_ip``.

``private_ip`` covers host addresses in RFC1918 (10/8, 172.16/12, 192.168/16)
and CGNAT/tailnet (100.64.0.0/10) space, which name a particular machine's
network rather than the product. Loopback (127.0.0.0/8), ``0.0.0.0``, public
addresses (including the well-known metadata endpoints in
``PUBLIC_ADDRESS_ALLOWLIST``) and CIDR network literals such as
``10.0.0.0/8`` are not findings. A line that must carry a private address --
the SSRF guard's own fixtures are the case in point -- says so explicitly with
the ``public-safety: allow-private-ip`` pragma comment, so the exemption is
reviewable per line instead of exempting a whole directory.

Personal identifiers that are not machine names or e-mail shapes (account
handles, a person's name, old account ids) come from the checked-in deny list
``.public-safety-denylist`` plus the ``XPST_PUBLIC_SAFETY_DENYLIST`` environment
variable. The file holds the tokens that are safe to publish and is loaded in
every mode; the environment variable holds the identifiers that must never be
committed and is filled from a repository secret in CI. The file also carries
``allow:`` lines for the product-level identifiers D-2 permits (project URLs,
the bundle id).

A deny-list entry is either a plaintext token or ``sha256:<hex>``. The hashed
form exists so the maintainer's own identifiers can be enforced without being
published in the file that bans them: every word-shaped run in the scanned text
is hashed and compared, so the match is exact and case-insensitive, and a
finding still never carries the value. ``XPST_PUBLIC_SAFETY_DENYLIST_SHA256``
carries the hashed half of the private list for the same reason.

Absolute home paths for any OS use a shared placeholder allow-list so that
documentation like ``/Users/<user>``, ``C:\\Users\\tester`` or ``/home/xpst``
stays clean while a real machine username is reported.

Two further categories cover leaks the audit found the gate blind to:

``agent_profile_path`` -- a private host agent runner path
(``.hermes/profiles/<name>/...``), which names a local profile even when the
home directory in front of it is masked.

``fixture_post_id`` -- a realistic platform post identifier in a fixture or
test: an 11-character YouTube/Instagram-shaped id, or an 18-19 digit snowflake
whose bit-packed timestamp lands in the product's own lifetime. Synthetic
fixtures use ``fic-*`` ids, ``exampleVid01``-style placeholders, or snowflakes
whose decoded timestamp is deliberately outside that window, so a captured
live id cannot be committed by accident. A line that must carry a realistic
shape -- the parser's own tests are the case in point -- says so with the
``public-safety: allow-fixture-id`` pragma.
"""

from __future__ import annotations

import argparse
import hashlib
import ipaddress
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:  # pragma: no cover - typing only (runtime uses postponed evaluation)
    from collections.abc import Iterable, Iterator

ROOT = Path(__file__).resolve().parents[1]
MAX_SCAN_BYTES = 2_000_000
MAX_BINARY_SCAN_BYTES = 8_000_000
MAX_ARTIFACT_MEMBER_BYTES = 64_000_000
PRINTABLE_MIN_RUN = 6

# Artifact-only categories that are reported but do not gate CI: built bundles
# vendor third-party ``*.dist-info/METADATA`` whose maintainer emails/phones are
# legitimate published metadata, not leaks we control.
ARTIFACT_INFORMATIONAL_KINDS = frozenset({"personal_email", "phone_number"})

SENSITIVE_FILE_PATTERNS = [
    re.compile(pattern, re.IGNORECASE)
    for pattern in [
        r"(^|[/\\])\.env(\..*)?$",
        r"(^|[/\\])credentials([/\\]|$)",
        r"(^|[/\\])sessions([/\\]|$)",
        r"(^|[/\\])\.xpst([/\\]|$)",
        r"(^|[/\\])\.crosspstr([/\\]|$)",
        r"(^|[/\\])state(_.*)?\.json$",
        r"(^|[/\\])quotas\.json$",
        r".*\.(pem|key|p12|pfx|keystore)$",
        r".*(token|cookies|session|client_secret|credentials).*\.json$",
    ]
]

# --- Neutral placeholders -------------------------------------------------
# Tokens that appear in documentation, tests and templates and must never be
# reported. Matching is case-insensitive on the whole segment.
PLACEHOLDER_TOKENS = {
    "xpst",
    "user",
    "users",
    "user_name",
    "username",
    "name",
    "you",
    "your",
    "yourname",
    "your-name",
    "your_name",
    "your-user",
    "test",
    "tests",
    "tester",
    "testuser",
    "test-user",
    "test_user",
    "alice",
    "bob",
    "example",
    "demo",
    "sample",
    "dummy",
    "fake",
    "placeholder",
    "ci",
    "runner",
    "runneradmin",
    "github",
    "actions",
    "root",
    "admin",
    "administrator",
    "local",
    "host",
    "machine",
    "someone",
    "person",
    "me",
    "owner",
    "dev",
    "developer",
    "maintainer",
    "maint",
    "contributor",
    "shared",
    "public",
    "home",
    "app",
    "appdata",
    "userprofile",
    "homepath",
    "systemprofile",
}
_PLACEHOLDER_PREFIXES = (
    "your",
    "my",
    "some",
    "test",
    "dummy",
    "fake",
    "placeholder",
    "example",
    "sample",
    "synthetic",
    "redacted",
    "anon",
    "xpst",
)


def _is_placeholder(segment: str) -> bool:
    """Return True when a path/user segment is a documented neutral placeholder."""
    if not segment:
        return True
    seg = segment.strip().strip("/\\")
    if not seg:
        return True
    if any(ch in seg for ch in "<>$%{}*?"):
        return True
    lowered = seg.lower()
    if lowered in PLACEHOLDER_TOKENS:
        return True
    if lowered.startswith("$") or lowered.startswith("%"):
        return True
    if seg.isdigit():
        return True
    for prefix in _PLACEHOLDER_PREFIXES:
        if lowered.startswith(prefix):
            return True
    # Anchor a home-path segment only when it looks like an account name.
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", seg):
        # Windows user segments may contain spaces, so keep letter-initial ones.
        if not re.fullmatch(r"[A-Za-z][A-Za-z0-9._ -]*", seg):
            return True
    return False


# --- Secret / credential shapes ------------------------------------------
SECRET_PATTERNS: list[tuple[str, re.Pattern[str]]] = [
    ("private_key", re.compile(r"-----BEGIN (?:RSA |EC |OPENSSH |DSA |PGP |ENCRYPTED )?PRIVATE KEY-----")),
    ("aws_access_key", re.compile(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b")),
    ("aws_secret_key", re.compile(r"(?i)\baws_?secret_?access_?key\b\s*[:=]\s*[\"']?([A-Za-z0-9/+=]{40})")),
    ("gcp_service_account", re.compile(r'"type"\s*:\s*"service_account"')),
    ("google_api_key", re.compile(r"\bAIza[0-9A-Za-z_-]{35}\b")),
    ("github_token", re.compile(r"\b(?:gh[pousr]|ghs)_[A-Za-z0-9_]{36,}\b")),
    (
        "api_token",
        re.compile(
            r"\b(?:"
            r"sk-(?:proj-)?[A-Za-z0-9_-]{20,}"
            r"|xox[baprs]-[0-9A-Za-z-]{10,}"
            r"|xapp-[0-9A-Za-z-]{10,}"
            r"|glpat-[A-Za-z0-9_-]{20,}"
            r"|npm_[A-Za-z0-9]{36}"
            r"|pypi-AgEIcHlwaS5vcmc[A-Za-z0-9_-]{10,}"
            r")\b"
        ),
    ),
]

# --- Personal data shapes -------------------------------------------------
HOME_PATH_PATTERNS: list[tuple[str, re.Pattern[str]]] = [
    ("home_path_macos", re.compile(r"(?<![\w])/Users/([A-Za-z0-9._-]+)")),
    ("home_path_linux", re.compile(r"(?<![\w])/home/([A-Za-z0-9._-]+)")),
    (
        "home_path_windows",
        re.compile(r"(?<![A-Za-z0-9])[A-Za-z]:\\{1,2}(?:Users|Documents and Settings)\\{1,2}([A-Za-z0-9._ -]+)"),
    ),
]

EMAIL_RE = re.compile(
    r"(?<![/\w.])"
    r"([A-Za-z0-9._%+-]+)@"
    r"([A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)+)"
)
# TLDs reserved for documentation/tests (RFC 2606/6761) are never personal.
EMAIL_ALLOWED_TLDS = {"test", "invalid", "localhost", "example", "local"}
EMAIL_ALLOWED_DOMAINS = {
    "users.noreply.github.com",
    "noreply.github.com",
    "github.com",
    "example.com",
    "example.org",
    "example.net",
    "localhost",
    "xpst.local",
    "opensource.local",
    "xpst.dev",
    "xpst.app",
    "nousresearch.com",
    "python.org",
    "pypi.org",
    "gnu.org",
    "opensource.org",
}
# TLDs that are really file extensions (e.g. "icons/128x128@2x.png").
NON_EMAIL_TLDS = {
    "png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "bmp", "tiff",
    "json", "py", "js", "ts", "txt", "md", "html", "css", "xml", "yaml",
    "yml", "toml", "sh", "exe", "dll", "so", "dylib", "app", "dmg", "zip",
    "gz", "whl", "rar", "mp4", "mov", "wav", "mp3", "pdf", "rst", "lock",
}

# Phone numbers require separators so that version strings, dates, hashes and
# long numeric runs are not reported.
PHONE_RE = re.compile(
    r"(?<![\w.])(?:\+?1[ .\-])?(?:\([2-9]\d{2}\)|[2-9]\d{2})[ .\-]\d{3}[ .\-]\d{4}(?![\w.])"
)

MACHINE_NAME_RE = re.compile(
    r"""(?ix)
    (?:
        (?:host(?:name)?|nodename|machine|server)\s*[:=]\s*['"]?
            ([A-Za-z0-9][A-Za-z0-9.-]*\.(?:local|lan|home|internal|localdomain))
      | (?<![\w.-])([A-Z][A-Za-z0-9]*(?:-[A-Za-z0-9]+)+\.(?:local|lan|home|internal|localdomain))\b
    )
    """
)

# Only uppercase environment-style assignments are treated as machine/user
# names; a lowercase ``username = ...`` in application code is a config field,
# not an identity. Real account names leaked inside paths are reported by the
# home-path categories above, and known personal identifiers come from the
# checked-in deny list (``.public-safety-denylist``) unioned with the
# ``XPST_PUBLIC_SAFETY_DENYLIST`` environment variable (see ``_denylist``).
USER_NAME_RE = re.compile(
    r"""(?x)(?<![A-Za-z0-9_])(?:USER|USERNAME|LOGNAME)\s*[:=]\s*['"]?([A-Za-z][A-Za-z0-9._-]{2,})"""
)
_USER_NAME_NON_VALUES = ("os", "environ", "getenv", "none", "null", "self", "str", "param", "arg", "env")

# --- Private host agent environment --------------------------------------
# A local agent runner path names a private profile even when the home
# directory in front of it is masked (``/home/<user>/.hermes/profiles/<name>/...``
# is clean under the home-path rule and still leaks the profile). The audit
# found three of these in a parity fixture, a proposal doc and a test docstring.
AGENT_PROFILE_PATH_RE = re.compile(r"\.hermes[/\\]profiles[/\\]([A-Za-z0-9._-]+)")
# Profile names that are the product's own or a documented placeholder.
AGENT_PROFILE_PLACEHOLDERS = frozenset({"xpst", "user", "your", "example", "test", "profile", "name"})

# --- Realistic post identifiers in fixtures ------------------------------
# A captured live post id is the leak the audit found 42 times: YouTube Shorts
# ids, X/TikTok snowflakes and Instagram shortcodes, all of which decode to a
# real post. Synthetic fixtures use ``fic-*`` ids, ``exampleVid01``-style
# placeholders, or snowflakes whose decoded timestamp is deliberately outside
# the product's lifetime, so this rule can reject the realistic shapes without
# touching them.
#
# The window is the product's own lifetime: xPST's first commit is 2026 and the
# rebuild is 2026, so a snowflake that decodes into 2025-2027 is a plausible
# live capture. Anything outside it (a 2019 API-docs example, a 2063 sentinel,
# a 1983 TikTok-shaped value) cannot be a post this product published.
FIXTURE_ID_WINDOW_START = "2025-01-01T00:00:00+00:00"
FIXTURE_ID_WINDOW_END = "2027-01-01T00:00:00+00:00"
# Bit-packed epoch offsets for the three snowflake formats in use.
_X_EPOCH_MS = 1288834974657  # Twitter/X: ((id >> 22) + epoch) ms
_IG_EPOCH_MS = 1314220021721  # Instagram media pk: ((id >> 23) + epoch) ms
# An 11-character base64url run: the YouTube video id / Instagram shortcode
# shape. ``is_realistic_post_id`` additionally requires it to mix cases and
# carry a digit, so ordinary words (``exampleVid``) and all-letter slugs stay
# clean.
FIXTURE_SHORTCODE_RE = re.compile(r"(?<![A-Za-z0-9_-])([A-Za-z0-9_-]{11})(?![A-Za-z0-9_-])")
# The shortcode shape alone is far too common to report on its own -- base64 in
# an SVG, a minified bundle and a lockfile hash all match it. What makes an
# 11-character run a *post id* is where it sits: a post URL's path segment, or
# the value of a post-id-shaped key. Those are the two shapes the audit found
# (``/shorts/<id>``, ``/reel/<id>``, ``VIDEO_ID = "<id>"``, ``code="<id>"``).
FIXTURE_SHORTCODE_CONTEXT_RE = re.compile(
    r"(?:"
    r"/(?:shorts|watch|embed|live|reel|reels|p|status|video|v)/"
    r"|[?&]v="
    r"|youtu\.be/"
    r"|(?:post_id|video_id|item_id|media_id|shortcode|VIDEO_ID|POST_ID|MEDIA_ID)"
    r"[\"']?\s*[:=]\s*[\"']"
    r")"
    r"([A-Za-z0-9_-]{11})(?![A-Za-z0-9_-])"
)
FIXTURE_SNOWFLAKE_RE = re.compile(r"(?<![0-9])([0-9]{18,19})(?![0-9])")
# Synthetic snowflake prefixes the repository already uses for fixtures. They
# are round sentinels (``1900000000000000001``), not captures, and the audit's
# own hardening recommendation is to allowlist them by prefix rather than to
# chase them with a timestamp window. A real X snowflake from the product's
# lifetime starts ``20``/``21``; a real TikTok one starts ``76``; neither is
# here, so a captured id still fires.
SYNTHETIC_SNOWFLAKE_PREFIXES = ("18000", "19000", "39000", "17800", "17900", "70000")
# Public vendor example ids, classified GENERIC by the audit: the YouTube
# Rickroll id is the canonical "any video" placeholder in vendor documentation
# and names no owner account.
PUBLIC_EXAMPLE_POST_IDS = frozenset({"dQw4w9WgXcQ"})
# A line whose subject IS a realistic id says so, exactly like the private-IP
# pragma, so the exemption is reviewable per line.
FIXTURE_ID_PRAGMA = "public-safety: allow-fixture-id"

# --- Private / internal IP addresses --------------------------------------
# D-2 forbids LAN and tailnet addresses in public material: a bare address from
# one of these blocks names somebody's home network, not the product, and only
# the fixtures whose *subject* is such an address should carry one. Only
# private IPv4 *host* addresses are reported -- RFC1918 plus the
# CGNAT/tailnet block -- and a dotted quad immediately followed by a CIDR
# prefix (``100.64.0.0/10``) is a network definition, not a host, so it stays
# clean. Loopback (127.0.0.0/8), the wildcard 0.0.0.0 and public addresses are
# never findings. This block needs no pragma of its own, which is the point.
_PRIVATE_NETWORKS: tuple[ipaddress.IPv4Network, ...] = tuple(
    ipaddress.IPv4Network(cidr) for cidr in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "100.64.0.0/10")
)
# Well-known public endpoints that sit numerically *inside* a private block.
# 100.100.100.200 is within 100.64.0.0/10 but is the Alibaba Cloud metadata
# service address the SSRF guard must accept; it identifies a provider, not a
# local network.
PUBLIC_ADDRESS_ALLOWLIST = frozenset({"100.100.100.200"})
IPV4_RE = re.compile(r"(?<![\d.])(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})(?![\d.])")
_CIDR_PREFIX_RE = re.compile(r"/(?:3[0-2]|[12]?\d)(?![\d.])")
# A fixture whose SUBJECT is a private address (the SSRF guard) marks that one
# line so the exemption is explicit and reviewable per line, instead of
# exempting the whole ``tests/`` directory.
PRIVATE_IP_PRAGMA = "public-safety: allow-private-ip"


def _ipv4_from_match(match: re.Match[str]) -> ipaddress.IPv4Address | None:
    """Return the IPv4 address a dotted-quad match spells, or None if invalid."""
    octets = [int(group) for group in match.groups()]
    if any(octet > 255 for octet in octets):
        return None
    return ipaddress.IPv4Address(".".join(str(octet) for octet in octets))


def is_private_ipv4(value: str) -> bool:
    """True when *value* is an RFC1918/CGNAT host address that must not leak."""
    try:
        address = ipaddress.IPv4Address(value)
    except ipaddress.AddressValueError:
        return False
    if str(address) in PUBLIC_ADDRESS_ALLOWLIST:
        return False
    return any(address in network for network in _PRIVATE_NETWORKS)


def _pragma_line_ranges(text: str) -> list[tuple[int, int]]:
    """Character spans of the lines carrying the private-IP pragma."""
    ranges: list[tuple[int, int]] = []
    offset = 0
    for line in text.splitlines(keepends=True):
        end = offset + len(line)
        if PRIVATE_IP_PRAGMA in line:
            ranges.append((offset, end))
        offset = end
    return ranges


def _line_ranges_with(text: str, marker: str) -> list[tuple[int, int]]:
    """Character spans of the lines containing *marker*."""
    ranges: list[tuple[int, int]] = []
    offset = 0
    for line in text.splitlines(keepends=True):
        end = offset + len(line)
        if marker in line:
            ranges.append((offset, end))
        offset = end
    return ranges


def _in_ranges(position: int, ranges: list[tuple[int, int]]) -> bool:
    return any(start <= position < end for start, end in ranges)


# --- Realistic post-id classification -------------------------------------
def _snowflake_timestamps(value: int) -> list[datetime]:
    """Every plausible timestamp a snowflake-shaped integer encodes.

    X packs ``((id >> 22) + 1288834974657)`` milliseconds; Instagram packs
    ``((id >> 23) + 1314220021721)``; TikTok packs ``id >> 32`` seconds. A
    value is only a finding when one of those decodes into the product's own
    lifetime, so a sentinel (``7000000000000000000`` -> 2021 for TikTok) and a
    public API-docs example (``1145033854441414656`` -> 2019 for X) stay clean.
    """
    stamps: list[datetime] = []
    for shift, epoch_ms in ((22, _X_EPOCH_MS), (23, _IG_EPOCH_MS)):
        try:
            stamps.append(datetime.fromtimestamp(((value >> shift) + epoch_ms) / 1000, timezone.utc))
        except (OverflowError, OSError, ValueError):
            continue
    try:
        stamps.append(datetime.fromtimestamp(value >> 32, timezone.utc))
    except (OverflowError, OSError, ValueError):
        pass
    return stamps


def is_realistic_post_id(value: str) -> bool:
    """True when *value* is a post id shape that could decode to a real post."""
    if value in PUBLIC_EXAMPLE_POST_IDS:
        return False
    if FIXTURE_SNOWFLAKE_RE.fullmatch(value):
        if value.startswith(SYNTHETIC_SNOWFLAKE_PREFIXES):
            return False
        start = datetime.fromisoformat(FIXTURE_ID_WINDOW_START)
        end = datetime.fromisoformat(FIXTURE_ID_WINDOW_END)
        return any(start <= stamp < end for stamp in _snowflake_timestamps(int(value)))
    if FIXTURE_SHORTCODE_RE.fullmatch(value):
        # A YouTube/Instagram id is base64url and mixes cases and digits; an
        # ordinary word or a slug does not.
        has_lower = any(ch.islower() for ch in value)
        has_upper = any(ch.isupper() for ch in value)
        has_digit = any(ch.isdigit() for ch in value)
        return has_digit and (has_lower or has_upper) and not value.islower() and not value.isupper()
    return False


# --- Personal-identifier deny list ----------------------------------------
# D-2 of docs/DIRECTION.md: zero personal data. The deny list is checked in as
# ``.public-safety-denylist`` (one token per line, ``#`` comments) for the
# tokens that are safe to publish; the personal identifiers that may never be
# committed arrive through ``XPST_PUBLIC_SAFETY_DENYLIST`` -- exported by hand
# for one-off local scans, and filled from the repository secret of that name
# by every workflow that runs this scanner. Both are unioned in every mode, so
# the gate cannot be widened by forgetting the environment. The file also
# carries ``allow:`` lines for the product-level identifiers D-2 permits:
# matching ignores banned tokens that occur inside one of those strings.
#
# The deny list file is exempt from its own scan -- it *is* the list of banned
# names -- and a finding still never carries the matched value.
_DENYLIST_ENV = "XPST_PUBLIC_SAFETY_DENYLIST"
_DENYLIST_SHA_ENV = "XPST_PUBLIC_SAFETY_DENYLIST_SHA256"
_DENYLIST_FILE_NAME = ".public-safety-denylist"
_DENYLIST_ALLOW_PREFIX = "allow:"
# `allow-name:` is the commit-identity guard's exact display-name exemption (the
# public GitHub org commits under its own name). The tree scanner has no display
# names, so it ignores the line rather than treating it as a banned token.
_DENYLIST_ALLOW_NAME_PREFIX = "allow-name:"
_DENYLIST_SHA_PREFIX = "sha256:"
# A word-shaped run: the unit a hashed deny-list entry is compared against.
# Matching a whole run (rather than a substring) is what keeps a hashed entry
# exact: a short token must not fire inside a longer word, and a dotted token
# must not fire inside a longer dotted name.
_DENY_WORD_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]*")


def _denylist_path(root: Path | None = None) -> Path:
    return Path(root if root is not None else ROOT) / _DENYLIST_FILE_NAME


def _read_denylist_file(root: Path | None = None) -> tuple[list[str], list[str]]:
    """Return ``(tokens, allowed_product_strings)`` from the checked-in deny list.

    A token is either plaintext or ``sha256:<hex>``; both forms are returned in
    the same list, and :func:`_denylist` splits them.
    """
    try:
        raw = _denylist_path(root).read_text(encoding="utf-8")
    except OSError:
        return [], []
    tokens: list[str] = []
    allowed: list[str] = []
    for line in raw.splitlines():
        entry = line.split("#", 1)[0].strip()
        if not entry:
            continue
        if entry.lower().startswith(_DENYLIST_ALLOW_NAME_PREFIX):
            # A display-name exemption for the commit-identity guard; not a
            # product string and not a banned token.
            continue
        if entry.lower().startswith(_DENYLIST_ALLOW_PREFIX):
            value = entry[len(_DENYLIST_ALLOW_PREFIX) :].strip()
            if value:
                allowed.append(value)
            continue
        tokens.append(entry)
    return tokens, allowed


def _is_sha_entry(entry: str) -> bool:
    return entry.lower().startswith(_DENYLIST_SHA_PREFIX)


def _sha_hex(entry: str) -> str:
    return entry[len(_DENYLIST_SHA_PREFIX) :].strip().lower()


def denylist_tokens(root: Path | None = None) -> list[str]:
    """Return the resolved deny-list tokens (checked-in file + env), deduped.

    Public so tests and CI can assert the gate is not silently empty and so
    fixture-cleanliness tests check the same list the scanner enforces. Hashed
    entries are returned in their ``sha256:<hex>`` form, so a caller can tell
    the two kinds apart without re-reading the file.
    """
    file_tokens, _allowed = _read_denylist_file(root)
    env_tokens = [token for token in re.split(r"[,\s]+", os.environ.get(_DENYLIST_ENV, "")) if token]
    sha_tokens = [
        token for token in re.split(r"[,\s]+", os.environ.get(_DENYLIST_SHA_ENV, "")) if token
    ]
    resolved: list[str] = []
    for token in [*file_tokens, *env_tokens, *sha_tokens]:
        lowered = token.lower()
        if lowered not in resolved:
            resolved.append(lowered)
    return resolved


def denylist_sha256(root: Path | None = None) -> list[str]:
    """Return the hex digests of every hashed deny-list entry."""
    return [_sha_hex(token) for token in denylist_tokens(root) if _is_sha_entry(token)]


def _product_allow_pattern(root: Path | None = None) -> re.Pattern[str] | None:
    """Compiled pattern for the product-level identifiers the deny list allows."""
    _tokens, allowed = _read_denylist_file(root)
    unique = sorted({value for value in allowed if value}, key=len, reverse=True)
    if not unique:
        return None
    return re.compile("|".join(re.escape(value) for value in unique), re.IGNORECASE)


def _denylist(root: Path | None = None) -> list[re.Pattern[str]]:
    """Compiled plaintext deny-list patterns (hashed entries are separate)."""
    return [
        re.compile(r"(?<![\w.-])" + re.escape(token) + r"(?![\w.-])", re.IGNORECASE)
        for token in denylist_tokens(root)
        if not _is_sha_entry(token)
    ]


def _denylist_sha_set(root: Path | None = None) -> frozenset[str]:
    return frozenset(denylist_sha256(root))


def _sha256(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _is_denylist_file(label: str) -> bool:
    """True when a path or artifact-member label is the deny list itself."""
    return label.replace("\\", "/").rsplit("/", 1)[-1].split("!")[-1] == _DENYLIST_FILE_NAME


@dataclass
class Finding:
    path: str
    kind: str
    detail: str

    def to_dict(self) -> dict[str, str]:
        return {"path": self.path, "kind": self.kind, "detail": self.detail}


def _summarize(findings: Iterable[Finding]) -> dict[str, Any]:
    by_category: dict[str, int] = {}
    by_file: dict[str, int] = {}
    for finding in findings:
        by_category[finding.kind] = by_category.get(finding.kind, 0) + 1
        by_file[finding.path] = by_file.get(finding.path, 0) + 1
    return {"counts_by_category": by_category, "counts_by_file": by_file}


# --- Core text scanner ---------------------------------------------------
def _scan_text(
    text: str,
    label: str,
    *,
    denylist: list[re.Pattern[str]] | None = None,
    denylist_sha: frozenset[str] | None = None,
    product_allow: re.Pattern[str] | None = None,
    binary: bool = False,
) -> list[Finding]:
    """Scan a single text blob. Never returns the matched value.

    ``binary`` marks text recovered from executable/compressed members: email and
    phone shapes are skipped there because such data is almost always noise.
    ``product_allow`` masks the product-level identifiers the deny list permits
    (project URLs, the bundle id) before deny-list matching. ``denylist_sha``
    holds the hex digests of hashed deny-list entries, matched by hashing each
    word-shaped run in the text.
    """
    findings: list[Finding] = []
    denylist = denylist or []
    denylist_sha = denylist_sha or frozenset()

    for kind, pattern in SECRET_PATTERNS:
        for match in pattern.finditer(text):
            findings.append(Finding(label, kind, f"Matched high-confidence pattern near offset {match.start()}."))

    for kind, pattern in HOME_PATH_PATTERNS:
        for match in pattern.finditer(text):
            segment = match.group(1)
            if _is_placeholder(segment):
                continue
            findings.append(Finding(label, kind, "Absolute home path with a non-placeholder user segment."))

    if not binary:
        for match in EMAIL_RE.finditer(text):
            local, domain = match.group(1), match.group(2).lower()
            tld = domain.rsplit(".", 1)[-1]
            if len(local) < 2 or not any(ch.isalpha() for ch in local):
                # Compressed/binary data frequently yields single-char local parts.
                continue
            local_head = re.split(r"[._%+-]", local.lower())[0]
            if local_head in PLACEHOLDER_TOKENS or local_head.startswith(_PLACEHOLDER_PREFIXES):
                # Documentation placeholders like your.email@domain.
                continue
            if any(label.isdigit() for label in domain.split(".")):
                continue
            if tld in NON_EMAIL_TLDS or tld in EMAIL_ALLOWED_TLDS:
                continue
            if domain in EMAIL_ALLOWED_DOMAINS:
                continue
            findings.append(Finding(label, "personal_email", "Non-project email address."))

        for match in PHONE_RE.finditer(text):
            value = match.group(0)
            digits = re.sub(r"\D", "", value)
            if len(digits) not in (10, 11):
                continue
            findings.append(Finding(label, "phone_number", "Phone-number-shaped value."))

    for match in MACHINE_NAME_RE.finditer(text):
        value = (match.group(1) or match.group(2) or "").strip()
        host = value.split(".")[0]
        if _is_placeholder(host):
            continue
        findings.append(Finding(label, "machine_name", "Hostname-style machine name."))

    # A bare hostname (no ``.local``/``.lan`` suffix) is the shape the audit
    # found in a release doc: ``MACHINE_NAME_RE`` only matches suffixed names,
    # so an owner hostname printed as prose was invisible. The deny list is the
    # right home for a specific hostname, and the hashed half of it is how the
    # owner's own host is enforced without being published.
    for match in AGENT_PROFILE_PATH_RE.finditer(text):
        profile = match.group(1)
        if profile.lower() in AGENT_PROFILE_PLACEHOLDERS or _is_placeholder(profile):
            continue
        findings.append(
            Finding(label, "agent_profile_path", "Private host agent profile path (.hermes/profiles/<name>).")
        )

    # Realistic post identifiers: a captured live id must not reach a fixture.
    # Only text files are checked -- a binary asset's byte runs are noise -- and
    # a line whose subject IS the shape opts out with the pragma. The shortcode
    # shape is only reported in post-id context (a post URL or a post-id key),
    # because the bare 11-character run is ordinary base64.
    if not binary:
        fixture_pragma_spans = _line_ranges_with(text, FIXTURE_ID_PRAGMA)
        for pattern in (FIXTURE_SNOWFLAKE_RE, FIXTURE_SHORTCODE_CONTEXT_RE):
            for match in pattern.finditer(text):
                if not is_realistic_post_id(match.group(1)):
                    continue
                if _in_ranges(match.start(), fixture_pragma_spans):
                    continue
                findings.append(
                    Finding(label, "fixture_post_id", "Realistic platform post id shape in a fixture or test.")
                )

    for match in USER_NAME_RE.finditer(text):
        segment = match.group(1)
        lowered = segment.lower()
        if lowered in _USER_NAME_NON_VALUES or any(lowered.startswith(p) for p in _USER_NAME_NON_VALUES):
            continue
        if _is_placeholder(segment):
            continue
        findings.append(Finding(label, "user_name", "Explicit machine/user-name assignment."))

    # Private IPv4 host addresses. Applies to binary members too: a bundled
    # extension or a build stamp carries the same LAN address a source file does.
    pragma_spans = _pragma_line_ranges(text) if PRIVATE_IP_PRAGMA in text else []
    for match in IPV4_RE.finditer(text):
        address = _ipv4_from_match(match)
        if address is None or not is_private_ipv4(str(address)):
            continue
        if _CIDR_PREFIX_RE.match(text, match.end()):
            # ``100.64.0.0/10`` declares a network; it names no host.
            continue
        if any(start <= match.start() < end for start, end in pragma_spans):
            continue
        findings.append(Finding(label, "private_ip", "Private (RFC1918/CGNAT) host address."))

    deny_haystack = _mask_products(text, product_allow)
    for pattern in denylist:
        match = pattern.search(deny_haystack)
        if match is None:
            continue
        if _is_placeholder(match.group(0)):
            # A documented placeholder (``example``, ``demo``, ...) always wins
            # over the deny list, so an over-broad operator token cannot flag
            # the documentation it was meant to protect.
            continue
        findings.append(Finding(label, "user_name", "Matched configured personal-identifier deny list."))

    if denylist_sha:
        # Hashed entries: hash each word-shaped run and compare. The run is the
        # unit, so the match is exact and case-insensitive, and the value never
        # has to exist in the repository.
        for match in _DENY_WORD_RE.finditer(deny_haystack):
            word = match.group(0)
            if _is_placeholder(word):
                continue
            if _sha256(word.lower()) in denylist_sha:
                findings.append(
                    Finding(label, "user_name", "Matched configured personal-identifier deny list (hashed).")
                )
                break

    return findings


def _mask_products(text: str, product_allow: re.Pattern[str] | None) -> str:
    """Blank out deny-list-exempt product identifiers, preserving offsets."""
    if product_allow is None:
        return text
    return product_allow.sub(lambda match: "\x00" * len(match.group(0)), text)


def scan_text(text: str, label: str, root: Path | None = None) -> list[Finding]:
    """Public wrapper used by tests and CI to scan an in-memory blob."""
    return _scan_text(
        text,
        label,
        denylist=_denylist(root),
        denylist_sha=_denylist_sha_set(root),
        product_allow=_product_allow_pattern(root),
    )


# --- Working-tree scan ---------------------------------------------------
def _git_publishable_files(root: Path) -> list[Path]:
    result = subprocess.run(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        return [path for path in root.rglob("*") if path.is_file() and ".git" not in path.parts]
    return [root / line.strip() for line in result.stdout.splitlines() if line.strip()]


def _is_binary(data: bytes) -> bool:
    return b"\x00" in data[:4096]


def _read_text(path: Path) -> str | None:
    try:
        data = path.read_bytes()
    except OSError:
        return None
    if len(data) > MAX_SCAN_BYTES:
        data = data[:MAX_SCAN_BYTES]
    return data.decode("utf-8", errors="ignore")


def scan_public_safety(root: Path = ROOT, paths: list[Path] | None = None) -> dict[str, Any]:
    """Return publishable-file scan results (no matched values)."""
    root = root.resolve()
    files = paths if paths is not None else _git_publishable_files(root)
    denylist = _denylist(root)
    denylist_sha = _denylist_sha_set(root)
    product_allow = _product_allow_pattern(root)
    findings: list[Finding] = []
    scanned = 0

    for path in files:
        path = Path(path)
        path = (root / path).resolve() if not path.is_absolute() else path.resolve()
        if not path.exists() or not path.is_file():
            continue
        try:
            rel = path.relative_to(root).as_posix()
        except ValueError:
            rel = str(path)

        if _is_denylist_file(rel):
            # The deny list IS the list of banned names; scanning it against
            # itself would flag every entry it exists to enforce.
            continue

        if any(pattern.match(rel) for pattern in SENSITIVE_FILE_PATTERNS):
            findings.append(
                Finding(rel, "sensitive_file", "Sensitive runtime/credential-looking file would be published.")
            )
            continue

        try:
            data = path.read_bytes()
        except OSError:
            continue
        if len(data) > MAX_SCAN_BYTES and _is_binary(data):
            if len(data) > MAX_BINARY_SCAN_BYTES:
                continue
            data = data[:MAX_BINARY_SCAN_BYTES]
        elif len(data) > MAX_SCAN_BYTES:
            data = data[:MAX_SCAN_BYTES]
        scanned += 1
        # Binary assets (icons, archives, fonts) can embed absolute build paths
        # in their metadata; scan extracted printable strings, not the raw bytes.
        binary = _is_binary(data)
        text = "\n".join(_printable_runs(data)) if binary else data.decode("utf-8", errors="ignore")
        findings.extend(
            _scan_text(
                text,
                rel,
                denylist=denylist,
                denylist_sha=denylist_sha,
                product_allow=product_allow,
                binary=binary,
            )
        )

    summary = _summarize(findings)
    return {
        "mode": "tree",
        "ok": not findings,
        "scanned_files": scanned,
        "findings": [f.to_dict() for f in findings],
        **summary,
    }


# --- Artifact scan -------------------------------------------------------
TEXT_SUFFIXES = {
    ".py", ".txt", ".md", ".rst", ".json", ".js", ".mjs", ".cjs", ".ts", ".qml",
    ".qmltypes", ".html", ".css", ".yaml", ".yml", ".toml", ".ini", ".cfg", ".sh",
    ".bash", ".zsh", ".ps1", ".bat", ".cmd", ".rs", ".c", ".h", ".cpp", ".java",
    ".kt", ".swift", ".xml", ".plist", ".strings", ".po", ".pot", ".csv", ".tsv",
    ".lock", ".spec", ".conf", ".env", ".service", ".desktop", ".js.map",
}


def _printable_runs(data: bytes, min_run: int = PRINTABLE_MIN_RUN) -> Iterator[str]:
    """Yield printable ASCII runs from a binary blob (a cheap ``strings``)."""
    current: list[str] = []
    for byte in data:
        if 0x20 <= byte < 0x7F or byte in (0x09,):
            current.append(chr(byte))
        else:
            if len(current) >= min_run:
                yield "".join(current)
            current = []
    if len(current) >= min_run:
        yield "".join(current)


def _scan_member_bytes(
    data: bytes,
    label: str,
    denylist: list[re.Pattern[str]],
    product_allow: re.Pattern[str] | None = None,
    denylist_sha: frozenset[str] | None = None,
) -> list[Finding]:
    if len(data) > MAX_ARTIFACT_MEMBER_BYTES:
        data = data[:MAX_ARTIFACT_MEMBER_BYTES]
    # Binary/executable members are scanned as extracted printable strings.
    binary = _is_binary(data)
    text = "\n".join(_printable_runs(data)) if binary else data.decode("utf-8", errors="ignore")
    return _scan_text(
        text,
        label,
        denylist=denylist,
        denylist_sha=denylist_sha,
        product_allow=product_allow,
        binary=binary,
    )


def _iter_zip_members(path: Path) -> Iterator[tuple[str, bytes]]:
    with zipfile.ZipFile(path) as archive:
        for info in archive.infolist():
            if info.is_dir():
                continue
            try:
                yield info.filename, archive.read(info)
            except (RuntimeError, zipfile.BadZipFile, OSError):
                continue


def _iter_tar_members(path: Path) -> Iterator[tuple[str, bytes]]:
    with tarfile.open(path) as archive:
        for member in archive.getmembers():
            if not member.isfile():
                continue
            try:
                handle = archive.extractfile(member)
            except (tarfile.TarError, OSError):
                continue
            if handle is None:
                continue
            yield member.name, handle.read()


def _iter_dir_members(path: Path) -> Iterator[tuple[str, bytes]]:
    for child in sorted(path.rglob("*")):
        if not child.is_file() or child.is_symlink():
            continue
        try:
            size = child.stat().st_size
        except OSError:
            continue
        if size > MAX_ARTIFACT_MEMBER_BYTES:
            continue
        try:
            data = child.read_bytes()
        except OSError:
            continue
        yield child.relative_to(path).as_posix(), data


def _iter_dmg_members(path: Path) -> Iterator[tuple[str, bytes]]:
    """Mount a .dmg read-only and walk it; fall back to raw string extraction."""
    if sys.platform != "darwin" or shutil.which("hdiutil") is None:
        yield path.name, path.read_bytes()
        return
    mountpoint = Path(tempfile.mkdtemp(prefix="xpst-dmg-"))
    attached = False
    try:
        result = subprocess.run(
            ["hdiutil", "attach", str(path), "-nobrowse", "-readonly", "-mountpoint", str(mountpoint)],
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode != 0:
            yield path.name, path.read_bytes()
            return
        attached = True
        yield from _iter_dir_members(mountpoint)
    finally:
        if attached:
            subprocess.run(["hdiutil", "detach", str(mountpoint), "-force"], capture_output=True, check=False)
        shutil.rmtree(mountpoint, ignore_errors=True)


def _iter_artifact_members(path: Path) -> Iterator[tuple[str, bytes]]:
    suffix = path.suffix.lower()
    if path.is_dir():
        yield from _iter_dir_members(path)
    elif suffix in {".zip", ".whl", ".egg", ".jar", ".apk"}:
        yield from _iter_zip_members(path)
    elif suffix in {".tar", ".gz", ".tgz", ".bz2", ".xz"}:
        yield from _iter_tar_members(path)
    elif suffix == ".dmg":
        yield from _iter_dmg_members(path)
    else:
        yield path.name, path.read_bytes()


def _split_artifact_findings(findings: list[Finding]) -> tuple[list[Finding], list[Finding]]:
    """Split artifact findings into gating vs informational.

    Built bundles vendor third-party distributions (``*.dist-info/METADATA``)
    whose maintainer emails/phones are legitimate published metadata, so those
    two categories are reported but do not fail the artifact gate. Build-path,
    identity and credential leaks always gate.
    """
    gating = [f for f in findings if f.kind not in ARTIFACT_INFORMATIONAL_KINDS]
    informational = [f for f in findings if f.kind in ARTIFACT_INFORMATIONAL_KINDS]
    return gating, informational


def scan_artifact(path: Path, root: Path | None = None) -> dict[str, Any]:
    """Scan a built artifact (archive, .app tree or PyInstaller onedir)."""
    path = Path(path)
    denylist = _denylist(root)
    denylist_sha = _denylist_sha_set(root)
    product_allow = _product_allow_pattern(root)
    findings: list[Finding] = []
    scanned = 0
    members = 0
    if not path.exists():
        return {"mode": "artifact", "artifact": str(path), "ok": True, "scanned_files": 0, "findings": []}

    for name, data in _iter_artifact_members(path):
        members += 1
        label = f"{path}/{name}" if path.is_dir() else f"{path.name}!{name}"
        if _is_denylist_file(label):
            # The checked-in deny list is the list of banned names, not a leak.
            continue
        scanned += 1
        findings.extend(_scan_member_bytes(data, label, denylist, product_allow, denylist_sha))

    gating, informational = _split_artifact_findings(findings)
    summary = _summarize(gating)
    return {
        "mode": "artifact",
        "artifact": str(path),
        "ok": not gating,
        "scanned_files": scanned,
        "members": members,
        "findings": [f.to_dict() for f in gating],
        "informational_findings": [f.to_dict() for f in informational],
        **summary,
    }


def scan_artifacts(paths: list[Path]) -> dict[str, Any]:
    findings: list[Finding] = []
    informational: list[Finding] = []
    scanned = 0
    artifacts: list[dict[str, Any]] = []
    for path in paths:
        result = scan_artifact(path)
        artifacts.append(
            {
                "artifact": result["artifact"],
                "members": result.get("members", 0),
                "findings": len(result["findings"]),
                "informational_findings": len(result.get("informational_findings", [])),
            }
        )
        scanned += result["scanned_files"]
        findings.extend(Finding(**f) for f in result["findings"])
        informational.extend(Finding(**f) for f in result.get("informational_findings", []))
    summary = _summarize(findings)
    return {
        "mode": "artifacts",
        "ok": not findings,
        "scanned_files": scanned,
        "artifacts": artifacts,
        "findings": [f.to_dict() for f in findings],
        "informational_findings": [f.to_dict() for f in informational],
        **summary,
    }


# --- History scan (report only) -----------------------------------------
def _git(root: Path, *args: str) -> str:
    result = subprocess.run(["git", *args], cwd=root, capture_output=True, text=True, check=False)
    return result.stdout


def _tree_blobs(root: Path, commit: str) -> list[str]:
    out = _git(root, "ls-tree", "-r", "-z", commit)
    blobs: list[str] = []
    for entry in out.split("\0"):
        if not entry:
            continue
        meta, _, _name = entry.partition("\t")
        parts = meta.split()
        if len(parts) >= 3 and parts[1] == "blob":
            blobs.append(parts[2])
    return blobs


def scan_history(root: Path = ROOT, *, sample_commits: int | None = None) -> dict[str, Any]:
    """Walk every commit/blob reachable from any ref. Report only, never values."""
    root = root.resolve()
    denylist = _denylist(root)
    denylist_sha = _denylist_sha_set(root)
    product_allow = _product_allow_pattern(root)
    commits = [c for c in _git(root, "rev-list", "--all").split() if c]

    # object -> path hints (informational, masked to paths already in the repo).
    obj_path: dict[str, str] = {}
    for line in _git(root, "rev-list", "--objects", "--all").splitlines():
        parts = line.split(" ", 1)
        if len(parts) == 2:
            obj_path[parts[0]] = parts[1]

    # Which blobs each commit's tree contains.
    commit_blobs: dict[str, list[str]] = {}
    all_blobs: set[str] = set()
    for commit in commits:
        blobs = _tree_blobs(root, commit)
        commit_blobs[commit] = blobs
        all_blobs.update(blobs)

    # Read every distinct blob once, in a single cat-file batch.
    blob_bytes: dict[str, bytes] = {}
    blob_list = sorted(all_blobs)
    if blob_list:
        proc = subprocess.Popen(
            ["git", "cat-file", "--batch"],
            cwd=root,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        )
        data, _ = proc.communicate(("\n".join(blob_list) + "\n").encode())
        index = 0
        while index < len(data):
            newline = data.index(b"\n", index)
            header = data[index:newline].decode("utf-8", "ignore").split()
            if len(header) < 3:
                break
            sha, _kind, size = header[0], header[1], int(header[2])
            body = data[newline + 1 : newline + 1 + size]
            index = newline + 1 + size + 1
            blob_bytes[sha] = body

    # Scan each blob once; remember which categories it triggers. Binary blobs
    # are reduced to printable strings first, exactly like the tree/artifact scans.
    blob_categories: dict[str, set[str]] = {}
    for sha, raw in blob_bytes.items():
        hint = obj_path.get(sha, sha)
        if _is_denylist_file(hint):
            # History carries every past version of the deny list itself; it is
            # the list of banned names, not a leak.
            continue
        binary = _is_binary(raw)
        text = "\n".join(_printable_runs(raw)) if binary else raw.decode("utf-8", "ignore")
        kinds = {
            f.kind
            for f in _scan_text(
                text,
                hint,
                denylist=denylist,
                denylist_sha=denylist_sha,
                product_allow=product_allow,
                binary=binary,
            )
        }
        if kinds:
            blob_categories[sha] = kinds

    category_commits: dict[str, list[str]] = {}
    category_paths: dict[str, set[str]] = {}
    for commit, blobs in commit_blobs.items():
        for sha in blobs:
            kinds = blob_categories.get(sha)
            if not kinds:
                continue
            for kind in kinds:
                category_commits.setdefault(kind, []).append(commit)
                hint = obj_path.get(sha)
                if hint:
                    category_paths.setdefault(kind, set()).add(hint)

    category_commit_counts = {kind: len(set(v)) for kind, v in category_commits.items()}
    result: dict[str, Any] = {
        "mode": "history",
        "ok": not category_commits,
        "commits_scanned": len(commits),
        "blobs_scanned": len(blob_bytes),
        "categories": sorted(category_commit_counts),
        "counts_by_category_commits": category_commit_counts,
        "category_commits": {kind: sorted(set(v)) for kind, v in category_commits.items()},
        "category_paths": {kind: sorted(v) for kind, v in category_paths.items()},
        "raw_values_recorded": False,
    }
    if sample_commits is not None:
        result["category_commits"] = {
            kind: shas[:sample_commits] for kind, shas in result["category_commits"].items()
        }
    return result


# --- CLI -----------------------------------------------------------------
def _print_summary(result: dict[str, Any]) -> None:
    mode = result.get("mode", "tree")
    if mode == "history":
        print(
            f"History scan: {result['commits_scanned']} commits, "
            f"{result['blobs_scanned']} blobs, categories={result['categories']}"
        )
        for kind, count in sorted(result["counts_by_category_commits"].items()):
            paths = result.get("category_paths", {}).get(kind, [])
            print(f"  {kind}: {count} commits; example paths={paths[:5]}")
            print(f"    commits: {result['category_commits'][kind]}")
        return
    print(f"Scanned {result.get('scanned_files', 0)} files in {mode} mode.")
    for finding in result["findings"]:
        print(f"{finding['path']}: {finding['kind']} - {finding['detail']}")
    print(f"Counts by category: {result.get('counts_by_category', {})}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Scan files, artifacts and history for personal data and secrets")
    parser.add_argument("--json", action="store_true", help="Print machine-readable JSON")
    parser.add_argument("--report", type=Path, help="Write the JSON report to this path")
    parser.add_argument("--artifact", action="append", default=[], help="Artifact path to scan (repeatable)")
    parser.add_argument("--artifacts", action="append", default=[], help="Directory tree of artifacts to scan")
    parser.add_argument("--history", action="store_true", help="Scan the full git history (report only)")
    parser.add_argument("--sample-commits", type=int, help="Limit commit SHAs per category in history output")
    parser.add_argument("--no-fail", action="store_true", help="Always exit 0 (report only)")
    parser.add_argument("--fail-on-history", action="store_true", help="Exit non-zero when history has findings")
    parser.add_argument(
        "--check-denylist",
        action="store_true",
        help="Exit non-zero when the deny list (checked-in file + env var) is empty; scans nothing",
    )
    args = parser.parse_args(argv)

    if args.check_denylist:
        tokens = denylist_tokens(ROOT)
        _file_tokens, allowed = _read_denylist_file(ROOT)
        if not tokens:
            print(
                f"Deny list is empty: no tokens in {_denylist_path(ROOT)} or ${_DENYLIST_ENV}.",
                file=sys.stderr,
            )
            return 1
        hashed = sum(1 for token in tokens if _is_sha_entry(token))
        print(
            f"Deny list loaded: {len(tokens)} token(s) from {_DENYLIST_FILE_NAME}, "
            f"${_DENYLIST_ENV} and ${_DENYLIST_SHA_ENV} ({hashed} hashed); "
            f"{len(allowed)} product identifier(s) allowed."
        )
        return 0

    if args.history:
        result = scan_history(ROOT, sample_commits=args.sample_commits)
        fail = (not result["ok"]) and args.fail_on_history
    elif args.artifact or args.artifacts:
        artifact_paths: list[Path] = []
        for item in args.artifact + args.artifacts:
            p = Path(item)
            if p.is_dir():
                # accept a dist dir: scan each artifact inside it.
                children = [
                    c
                    for c in sorted(p.iterdir())
                    if c.is_file()
                    and c.suffix.lower()
                    in {
                        ".dmg",
                        ".zip",
                        ".whl",
                        ".tar",
                        ".gz",
                        ".tgz",
                        ".app",
                    }
                ]
                if children:
                    artifact_paths.extend(children)
                else:
                    artifact_paths.append(p)
            else:
                artifact_paths.append(p)
        result = scan_artifacts(artifact_paths)
        fail = not result["ok"]
    else:
        result = scan_public_safety(ROOT)
        fail = not result["ok"]

    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(result, indent=2, sort_keys=True), encoding="utf-8")

    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        _print_summary(result)

    if args.no_fail:
        return 0
    return 1 if fail else 0


if __name__ == "__main__":
    raise SystemExit(main())
