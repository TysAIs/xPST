"""Helpers for the live-profile guard (``tests/conftest.py``).

Kept in their own module so the guard fixture and its negative-control tests
share one implementation: a guard whose logic is only exercised by the thing it
guards is a guard nobody has proven can fail.
"""

from __future__ import annotations

import logging.handlers
import os
from pathlib import Path

#: The operator's real profile. Resolved once, at import, from the real HOME —
#: a test that redirects HOME must not move the thing being guarded.
LIVE_PROFILE = Path(os.path.expanduser("~/.xpst"))


def snapshot(root: Path) -> dict[str, tuple[int, int]]:
    """Every file under ``root`` with its size and mtime, plus every directory.

    Directories are recorded with ``(-1, -1)`` so a test that merely *creates*
    a directory in the live profile is caught too.
    """
    state: dict[str, tuple[int, int]] = {}
    if not root.exists():
        return state
    for dirpath, dirnames, filenames in os.walk(root):
        for name in dirnames:
            state[os.path.join(dirpath, name)] = (-1, -1)
        for name in filenames:
            path = os.path.join(dirpath, name)
            try:
                stat = os.stat(path)
            except OSError:  # vanished mid-walk (a concurrent writer)
                continue
            state[path] = (stat.st_size, stat.st_mtime_ns)
    return state


def changes(
    before: dict[str, tuple[int, int]], after: dict[str, tuple[int, int]]
) -> list[str]:
    """Human-readable list of what a test did to the live profile."""
    out: list[str] = []
    for path in sorted(set(after) - set(before)):
        out.append(f"created {path}")
    for path in sorted(set(before) - set(after)):
        out.append(f"removed {path}")
    for path in sorted(set(before) & set(after)):
        if before[path] != after[path]:
            out.append(f"modified {path} ({before[path][0]} -> {after[path][0]} bytes)")
    return out


def live_handler_paths(opened: list[str]) -> list[str]:
    """The subset of ``opened`` that lands inside the live profile."""
    live = str(LIVE_PROFILE)
    return [path for path in opened if path == live or path.startswith(live + os.sep)]


def install_handler_spy(monkeypatch, opened: list[str]) -> None:
    """Record every ``RotatingFileHandler`` path opened from now on."""
    original_init = logging.handlers.RotatingFileHandler.__init__

    def _record(self, filename, *args, **kwargs):  # noqa: ANN001, ANN202
        opened.append(os.path.abspath(os.fspath(filename)))
        return original_init(self, filename, *args, **kwargs)

    monkeypatch.setattr(logging.handlers.RotatingFileHandler, "__init__", _record)
