"""Tests for the dashboard API server bind host and auth-exposure warning.

Covers audit item 2 (dashboard unsafe default + missing --host flag):

* ``start_dashboard`` binds to loopback (``127.0.0.1``) by default.
* The ``--host`` CLI flag overrides the bind address and is threaded through
  to ``start_dashboard``.
* Binding to a non-loopback address without configured auth emits a WARNING.

``uvicorn.run`` is mocked throughout so no socket is ever bound.
"""

import logging
from unittest.mock import patch

from click.testing import CliRunner

from xpst.cli import main
from xpst.dashboard.server import start_dashboard

# Fictional identities for the bio fixture (repo rule: zero personal data).
# Assertions below are built from these, so the page is checked against the
# configured handle rather than a handle hardcoded into the assertion.
YOUTUBE_HANDLE = "video_channel"
X_HANDLE = "sample_user"
TIKTOK_HANDLE = "sample.clips"
BIO_WEBSITE = "https://example.com"


def test_default_bind_host_is_loopback(tmp_path):
    """start_dashboard must default to 127.0.0.1, not 0.0.0.0."""
    with patch("xpst.dashboard.server.uvicorn.run") as mock_run:
        start_dashboard(config_dir=str(tmp_path))

    mock_run.assert_called_once()
    assert mock_run.call_args.kwargs["host"] == "127.0.0.1"


def test_explicit_host_is_passed_through(tmp_path):
    """An explicit host argument reaches uvicorn.run unchanged."""
    with patch("xpst.dashboard.server.uvicorn.run") as mock_run:
        start_dashboard(host="0.0.0.0", config_dir=str(tmp_path))

    assert mock_run.call_args.kwargs["host"] == "0.0.0.0"


def test_loopback_bind_does_not_warn(caplog, tmp_path):
    """The default loopback bind must not emit the exposure warning."""
    with patch("xpst.dashboard.server.uvicorn.run"), \
            caplog.at_level(logging.WARNING, logger="xpst.dashboard.server"):
        start_dashboard(config_dir=str(tmp_path))

    assert not any(
        "non-loopback" in rec.getMessage() for rec in caplog.records
    )


def test_non_loopback_without_auth_warns(caplog, tmp_path):
    """A non-loopback bind with no credentials configured must warn."""
    with patch("xpst.dashboard.server.uvicorn.run"), \
            patch(
                "xpst.dashboard.server._load_dashboard_auth",
                return_value=("", ""),
            ), \
            caplog.at_level(logging.WARNING, logger="xpst.dashboard.server"):
        start_dashboard(host="0.0.0.0", config_dir=str(tmp_path))

    warnings = [
        rec.getMessage()
        for rec in caplog.records
        if rec.levelno == logging.WARNING
    ]
    assert any("non-loopback" in msg for msg in warnings)
    assert any("0.0.0.0" in msg for msg in warnings)


def test_non_loopback_with_auth_does_not_warn(caplog, tmp_path):
    """A non-loopback bind with credentials configured must not warn."""
    with patch("xpst.dashboard.server.uvicorn.run"), \
            patch(
                "xpst.dashboard.server._load_dashboard_auth",
                return_value=("admin", "$2b$hash"),
            ), \
            caplog.at_level(logging.WARNING, logger="xpst.dashboard.server"):
        start_dashboard(host="0.0.0.0", config_dir=str(tmp_path))

    assert not any(
        "non-loopback" in rec.getMessage() for rec in caplog.records
    )


def test_cli_dashboard_defaults_to_loopback():
    """`xpst dashboard` with no flags binds to 127.0.0.1."""
    runner = CliRunner()
    with patch("xpst.dashboard.server.start_dashboard") as mock_start:
        result = runner.invoke(main, ["dashboard"])

    assert result.exit_code == 0, result.output
    mock_start.assert_called_once()
    assert mock_start.call_args.kwargs["host"] == "127.0.0.1"


def test_cli_dashboard_host_flag_overrides():
    """`xpst dashboard --host 0.0.0.0` threads the host through."""
    runner = CliRunner()
    with patch("xpst.dashboard.server.start_dashboard") as mock_start:
        result = runner.invoke(main, ["dashboard", "--host", "0.0.0.0"])

    assert result.exit_code == 0, result.output
    assert mock_start.call_args.kwargs["host"] == "0.0.0.0"


# ──────────────────────────────────────────────
# Link-in-Bio page (/bio + /bio/edit)
# ──────────────────────────────────────────────

import base64
import json
from pathlib import Path

import bcrypt
import yaml
from fastapi.testclient import TestClient

from xpst.config import XPSTConfig
from xpst.dashboard.server import _create_app


def _make_config(tmp_path, accounts=None, bio=None, auth=None):
    """Write a version-4 config.yaml into a fresh dir and return its path."""
    cfg_dir = tmp_path / "cfg"
    cfg_dir.mkdir(exist_ok=True)
    cfg = {
        "version": 4,
        "accounts": accounts or {},
        "bio": bio or {"handle": "", "links": []},
        "monitoring": {
            "dashboard_username": auth[0] if auth else "",
            "dashboard_password_hash": auth[1] if auth else "",
        },
    }
    (cfg_dir / "config.yaml").write_text(
        yaml.safe_dump(cfg, sort_keys=False), encoding="utf-8"
    )
    return str(cfg_dir)


def _auth_headers(user="admin", pwd="secret"):
    token = base64.b64encode(f"{user}:{pwd}".encode()).decode()
    return {"Authorization": f"Basic {token}"}


def _bio_app(tmp_path, **kwargs):
    return TestClient(_create_app(_make_config(tmp_path, **kwargs)))


def test_bio_page_renders_social_and_custom_links(tmp_path):
    """Enabled accounts with handles + bio.links all appear on /bio."""
    client = _bio_app(
        tmp_path,
        accounts={
            "youtube": {"enabled": True, "username": YOUTUBE_HANDLE},
            "x": {"enabled": True, "username": X_HANDLE},
            "instagram": {"enabled": False, "username": "hidden_ig"},
            "tiktok": {"enabled": True, "username": TIKTOK_HANDLE},
            "threads": {"enabled": False, "threads_user_id": "12345"},
        },
        bio={
            "handle": "Maintainer AI",
            "links": [{"label": "Website", "url": BIO_WEBSITE}],
        },
    )
    resp = client.get("/bio")
    assert resp.status_code == 200
    assert "text/html" in resp.headers["content-type"]
    html = resp.text
    assert "Maintainer AI" in html
    assert f"https://youtube.com/@{YOUTUBE_HANDLE}" in html
    assert f"https://x.com/{X_HANDLE}" in html
    assert f"https://tiktok.com/@{TIKTOK_HANDLE}" in html
    assert "https://instagram.com/hidden_ig" not in html   # disabled
    assert "https://threads.net/" not in html              # disabled
    assert '>Website<' in html
    assert BIO_WEBSITE in html


def test_bio_page_skips_disabled_and_handleless_accounts(tmp_path):
    """Accounts that are disabled or lack a handle must not be linked."""
    client = _bio_app(
        tmp_path,
        accounts={
            "youtube": {"enabled": True, "username": ""},        # no handle
            "x": {"enabled": False, "username": "ghost"},         # disabled
        },
    )
    html = client.get("/bio").text
    assert "youtube.com" not in html
    assert "x.com/ghost" not in html


def test_bio_page_escapes_html_in_config(tmp_path):
    """User-supplied handle/labels must be HTML-escaped (no injection)."""
    client = _bio_app(
        tmp_path,
        accounts={"x": {"enabled": True, "username": "alice"}},
        bio={"handle": "<script>alert(1)</script>", "links": []},
    )
    html = client.get("/bio").text
    assert "<script>alert(1)</script>" not in html
    assert "&lt;script&gt;" in html


def test_bio_page_is_public_when_auth_enabled(tmp_path):
    """/bio must stay public even when dashboard auth is configured."""
    pwd_hash = bcrypt.hashpw(b"secret", bcrypt.gensalt()).decode()
    client = _bio_app(tmp_path, auth=("admin", pwd_hash))
    resp = client.get("/bio")
    assert resp.status_code == 200
    assert "Powered by" in resp.text


def test_bio_edit_requires_auth(tmp_path):
    """/bio/edit must be protected by the same Basic auth as the dashboard."""
    pwd_hash = bcrypt.hashpw(b"secret", bcrypt.gensalt()).decode()
    client = _bio_app(tmp_path, auth=("admin", pwd_hash))

    assert client.get("/bio/edit").status_code == 401
    assert client.post("/bio/edit", data={}).status_code == 401
    assert client.get(
        "/bio/edit", headers=_auth_headers("admin", "wrong")
    ).status_code == 401

    resp = client.get("/bio/edit", headers=_auth_headers())
    assert resp.status_code == 200
    assert "Edit Link in Bio" in resp.text


def test_bio_edit_adds_link_and_persists(tmp_path):
    """POST /bio/edit updates config.yaml and the public page reflects it."""
    pwd_hash = bcrypt.hashpw(b"secret", bcrypt.gensalt()).decode()
    cfg_dir = _make_config(
        tmp_path,
        auth=("admin", pwd_hash),
        bio={"handle": "Maintainer", "links": [{"label": "Old", "url": "https://old.com"}]},
    )
    client = TestClient(_create_app(cfg_dir))

    resp = client.post(
        "/bio/edit",
        data={
            "handle": "Maintainer AI",
            "label_0": "Old",
            "url_0": "https://old.com",
            "new_label": "Newsletter",
            "new_url": "https://news.example.com",
        },
        headers=_auth_headers(),
        follow_redirects=False,
    )
    assert resp.status_code == 303

    config = XPSTConfig.load(str(Path(cfg_dir) / "config.yaml"))
    assert config.bio.handle == "Maintainer AI"
    assert config.bio.links == [
        {"label": "Old", "url": "https://old.com"},
        {"label": "Newsletter", "url": "https://news.example.com"},
    ]

    html = client.get("/bio").text
    assert "Maintainer AI" in html
    assert "https://news.example.com" in html


def test_bio_edit_removes_link(tmp_path):
    """Checking a link's Remove box deletes it on save."""
    pwd_hash = bcrypt.hashpw(b"secret", bcrypt.gensalt()).decode()
    cfg_dir = _make_config(
        tmp_path,
        auth=("admin", pwd_hash),
        bio={"handle": "Maintainer", "links": [
            {"label": "Keep", "url": "https://keep.com"},
            {"label": "Drop", "url": "https://drop.com"},
        ]},
    )
    client = TestClient(_create_app(cfg_dir))
    client.post(
        "/bio/edit",
        data={
            "handle": "Maintainer",
            "label_0": "Keep",
            "url_0": "https://keep.com",
            "label_1": "Drop",
            "url_1": "https://drop.com",
            "remove_1": "1",
        },
        headers=_auth_headers(),
    )
    config = XPSTConfig.load(str(Path(cfg_dir) / "config.yaml"))
    assert config.bio.links == [{"label": "Keep", "url": "https://keep.com"}]


def test_cli_bio_prints_url():
    """`xpst bio` prints the dashboard link-in-bio URL."""
    runner = CliRunner()
    result = runner.invoke(main, ["bio"])
    assert result.exit_code == 0, result.output
    assert "http://127.0.0.1:8080/bio" in result.output


def test_cli_bio_json_output():
    """`xpst bio --json` emits the URL as machine-readable JSON."""
    runner = CliRunner()
    result = runner.invoke(main, ["bio", "--json"])
    assert result.exit_code == 0, result.output
    assert '"url": "http://127.0.0.1:8080/bio"' in result.output


# ──────────────────────────────────────────────
# Core API routes: /, /health, /metrics, /state
# ──────────────────────────────────────────────

def _write_state(tmp_path, platforms=None, total=0):
    """Write a state.json into the cfg dir used by _bio_app/_make_config."""
    state_dir = Path(tmp_path) / "cfg"
    state_dir.mkdir(exist_ok=True)
    (state_dir / "state.json").write_text(
        json.dumps(
            {
                "posted_videos": {},
                "health": {
                    "platforms": platforms or {},
                    "total_processed": total,
                },
            }
        ),
        encoding="utf-8",
    )


def test_health_endpoint_reports_healthy(tmp_path):
    """GET /health returns 200 with aggregated platform health."""
    client = _bio_app(
        tmp_path,
        accounts={"youtube": {"enabled": True, "username": YOUTUBE_HANDLE}},
    )
    _write_state(
        tmp_path,
        platforms={"youtube": {"status": "ok"}},
        total=7,
    )
    resp = client.get("/health")
    assert resp.status_code == 200
    data = resp.json()
    assert data["status"] == "healthy"
    assert data["total_processed"] == 7
    assert data["platforms"]["youtube"]["status"] == "ok"


def test_health_endpoint_reports_degraded(tmp_path):
    """A platform with a non-ok status degrades the aggregate health."""
    client = _bio_app(tmp_path)
    _write_state(tmp_path, platforms={"x": {"status": "error"}})
    data = client.get("/health").json()
    assert data["status"] == "degraded"


def test_metrics_endpoint_returns_prometheus_text(tmp_path):
    """GET /metrics returns Prometheus text-format output."""
    client = _bio_app(tmp_path)
    resp = client.get("/metrics")
    assert resp.status_code == 200
    assert "text/plain" in resp.headers["content-type"]
    assert resp.text.lstrip().startswith("#")


def test_state_endpoint_requires_auth(tmp_path):
    """GET /state must be protected by the dashboard Basic auth."""
    pwd_hash = bcrypt.hashpw(b"secret", bcrypt.gensalt()).decode()
    client = _bio_app(tmp_path, auth=("admin", pwd_hash))
    assert client.get("/state").status_code == 401
    resp = client.get("/state", headers=_auth_headers())
    assert resp.status_code == 200


def test_state_endpoint_returns_summary(tmp_path):
    """Authenticated GET /state returns the analytics summary dict."""
    client = _bio_app(
        tmp_path,
        accounts={"youtube": {"enabled": True, "username": YOUTUBE_HANDLE}},
    )
    _write_state(tmp_path, platforms={"youtube": {"status": "ok"}}, total=3)
    data = client.get("/state").json()
    assert "total_processed" in data
    assert "platform_counts" in data


def test_dashboard_index_page_is_auth_protected(tmp_path, monkeypatch):
    """GET / serves an auth-protected landing page, not a 404.

    Pinned to the no-UI-build fallback: with ui/dist present the index is
    the built SPA (still auth-protected — see test_web_ui_qa.py).
    """
    monkeypatch.setenv("XPST_UI_DIST", str(tmp_path / "no-ui-build"))
    pwd_hash = bcrypt.hashpw(b"secret", bcrypt.gensalt()).decode()
    client = _bio_app(tmp_path, auth=("admin", pwd_hash))
    assert client.get("/").status_code == 401
    resp = client.get("/", headers=_auth_headers())
    assert resp.status_code == 200
    assert "text/html" in resp.headers["content-type"]
    assert "xPST Dashboard" in resp.text


def test_dashboard_index_links_to_features_not_linkedin(tmp_path, monkeypatch):
    """The dashboard index links to /health, /bio, /bio/edit — never linkedin."""
    monkeypatch.setenv("XPST_UI_DIST", str(tmp_path / "no-ui-build"))
    client = _bio_app(tmp_path)
    html = client.get("/").text
    for href in ("/health", "/state", "/metrics", "/bio", "/bio/edit"):
        assert f'href="{href}"' in html
    assert "linkedin" not in html.lower()

