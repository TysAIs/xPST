"""No test may touch the operator's live ``~/.xpst`` profile.

Regression evidence (2026-12-08, measured on merged main ``9d124af``): a full
pytest run grew the operator's real ``~/.xpst/logs/xpst.log`` by ~1.2 MB in a
single second-burst, with lines from ``xpst.platforms.tiktok``,
``xpst.platforms.threads``, ``xpst.utils.video``, ``xpst.token_refresh``,
``xpst.utils.credentials`` and ``xpst.utils.sessions``. Reproduced on a pristine
``5eed7dd`` worktree with four TikTok modules (58 passed, live log +122 bytes),
so it was pre-existing, not a regression.

Two distinct leaks, both closed here:

* **The log file.** ``tests/conftest.py`` pins ``XPST_CONFIG_DIR`` per test, but
  ``setup_logging()`` takes an explicit ``log_file`` and the CLI's ``post`` /
  ``run`` commands pass ``config.monitoring.log_file``, whose shipped default is
  the literal ``~/.xpst/logs/xpst.log``. A test that builds a config without
  overriding it (``XPSTConfig(config_dir=tmp)``) therefore opened a
  ``RotatingFileHandler`` on the operator's real log. Fixed at the source:
  ``monitoring.log_file`` is now in ``XPSTConfig._REBASABLE_PATH_FIELDS``, so an
  explicit ``XPST_CONFIG_DIR`` profile owns its log file the same way it already
  owned its credentials.
* **The token-refresh report.** ``warm_auth_status_cache()`` was handed a bare
  ``XPSTConfig()`` in three dashboard tests; the background refresh then wrote
  ``token_refresh.json`` into the real profile (and refreshed the real YouTube
  token). Those tests now load the profile's own config file.

The guard itself lives in ``tests/conftest.py`` (autouse, so it covers every
module): it snapshots the live profile before each test and fails the test if
anything under it changed, and a ``RotatingFileHandler`` spy fails the test if a
handler was opened on a path inside it. Both are cheap (a stat walk of ~2k
files, ~3 ms) and neither needs the live profile to exist — on CI it does not,
and the guard is then vacuous.
"""

from __future__ import annotations

from pathlib import Path

from live_profile_guard import LIVE_PROFILE, changes, snapshot

# ── the source fix: a profile owns its log file ─────────────────────────────


def test_a_config_dir_profile_owns_its_log_file(tmp_path, monkeypatch):
    """``XPST_CONFIG_DIR`` must move ``monitoring.log_file``, not just credentials.

    This is the defect the four TikTok modules hit: the CLI passed the shipped
    ``~/.xpst/logs/xpst.log`` straight to ``setup_logging()``.
    """
    from xpst.config import XPSTConfig

    monkeypatch.setenv("XPST_CONFIG_DIR", str(tmp_path))
    monkeypatch.delenv("XPST_LOG_FILE", raising=False)

    config = XPSTConfig.load(None)

    assert Path(config.config_dir) == tmp_path
    assert Path(config.monitoring.log_file) == tmp_path / "logs" / "xpst.log"
    assert str(LIVE_PROFILE) not in config.monitoring.log_file


def test_a_deliberate_log_file_is_never_rebased(tmp_path, monkeypatch):
    """An explicit ``XPST_LOG_FILE`` is a choice, not a shipped default."""
    from xpst.config import XPSTConfig

    monkeypatch.setenv("XPST_CONFIG_DIR", str(tmp_path))
    monkeypatch.setenv("XPST_LOG_FILE", "/var/log/xpst/xpst.log")

    config = XPSTConfig.load(None)

    assert config.monitoring.log_file == "/var/log/xpst/xpst.log"


def test_the_download_dir_moves_with_the_profile(tmp_path, monkeypatch):
    """The download dir is a shipped ``~/.xpst`` default, so the profile owns it.

    ``repair_local_setup`` (``xpst readiness --fix``, the dashboard's onboarding
    save) creates it, so a sandboxed first run used to create the operator's
    real ``~/.xpst/downloads``.
    """
    from xpst.config import XPSTConfig

    monkeypatch.setenv("XPST_CONFIG_DIR", str(tmp_path))
    monkeypatch.delenv("XPST_LOCAL_PATH", raising=False)

    config = XPSTConfig.load(None)

    assert Path(config.video.download_dir) == tmp_path / "downloads"


def test_a_deliberate_download_dir_is_never_rebased(tmp_path, monkeypatch):
    """A download dir the user chose is a choice, not a shipped default."""
    from xpst.config import XPSTConfig

    monkeypatch.setenv("XPST_CONFIG_DIR", str(tmp_path))
    config_file = tmp_path / "config.yaml"
    config_file.write_text(
        "version: 4\nvideo:\n  download_dir: /srv/media/xpst\n", encoding="utf-8"
    )

    config = XPSTConfig.load(str(config_file))

    assert config.video.download_dir == "/srv/media/xpst"


def test_the_reproducing_cli_path_opens_no_live_log_handler(
    tmp_path, live_profile_untouched
):
    """``xpst post --dry-run`` on a temp config must not touch the real log.

    This is the exact call path measured on 2026-12-08: ``cli.post`` →
    ``setup_logging(log_file=config.monitoring.log_file)``. The config here is
    built the way the TikTok tests build it — ``XPSTConfig(config_dir=...)``,
    which keeps the shipped ``~`` defaults — and the guard fixture fails the
    test if a handler lands on the live profile.
    """
    import json

    from click.testing import CliRunner

    from xpst.cli import main
    from xpst.config import XPSTConfig

    config = XPSTConfig(config_dir=str(tmp_path / "state"))
    for name in ("youtube", "x", "instagram", "threads", "facebook"):
        getattr(config, name).enabled = False
    config.tiktok.enabled = True
    config.tiktok.client_key = "key"
    config.tiktok.client_secret = "secret"  # noqa: S105 - test fixture
    config.tiktok.access_token = "tok"  # noqa: S105 - test fixture
    config_path = tmp_path / "config.yaml"
    config.save(str(config_path))

    clip = tmp_path / "v.mp4"
    clip.write_bytes(b"0" * 1024)

    result = CliRunner().invoke(
        main,
        [
            "--config", str(config_path),
            "post", "-v", str(clip), "-c", "proof", "-p", "tiktok",
            "--dry-run", "--json", "--now",
        ],
        obj={},
    )

    # The dry run is ready (the fixture config carries TikTok credentials), so
    # the command ran the whole `post` path — including `setup_logging` — and
    # still must not have opened the operator's log.
    assert result.exit_code == 0, result.output
    text = (result.stdout or result.output).strip()
    payload = json.loads(text[text.find("{"):])
    assert payload["ready"] is True

    live = [p for p in live_profile_untouched if p.startswith(str(LIVE_PROFILE))]
    assert not live, f"the CLI opened the operator's live log: {live}"


# ── the guard's own negative control ────────────────────────────────────────


def test_the_guard_notices_a_created_file():
    before = {"/live/a": (1, 1)}
    after = {"/live/a": (1, 1), "/live/b": (2, 2)}
    assert changes(before, after) == ["created /live/b"]


def test_the_guard_notices_a_grown_file():
    before = {"/live/xpst.log": (100, 1)}
    after = {"/live/xpst.log": (200, 2)}
    assert changes(before, after) == ["modified /live/xpst.log (100 -> 200 bytes)"]


def test_the_guard_notices_a_removed_file():
    before = {"/live/a": (1, 1)}
    assert changes(before, {}) == ["removed /live/a"]


def test_the_guard_is_silent_when_nothing_moved():
    state = {"/live/a": (1, 1), "/live/dir": (-1, -1)}
    assert changes(state, dict(state)) == []


def test_the_guard_snapshot_sees_directories(tmp_path):
    """A test that only *creates* a directory in the live profile is caught."""
    (tmp_path / "logs").mkdir()
    (tmp_path / "logs" / "xpst.log").write_text("x")
    state = snapshot(tmp_path)
    assert str(tmp_path / "logs") in state
    assert state[str(tmp_path / "logs")] == (-1, -1)
    assert state[str(tmp_path / "logs" / "xpst.log")][0] == 1
