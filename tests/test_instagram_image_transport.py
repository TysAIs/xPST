"""The Instagram feed-image transport truth, asserted against real behaviour.

Meta's Graph API publishes feed photos from a public image URL and cannot accept
an image file, so the Graph uploader refuses a local image with
``IG_GRAPH_API_IMAGE_NEEDS_URL``. Session mode (instagrapi) uploads a local
image, so the refusal is conditional on ``accounts.instagram.auth_mode``.

The preview must say the same thing before the tap: the route plan and the
preflight plan refuse a local Instagram image on the Graph path with the same
stable code and wording the uploader reports, and still accept a local image on
the session path and a local video on either path.
"""

from __future__ import annotations

import asyncio
from typing import TYPE_CHECKING, Any

from xpst.config import XPSTConfig
from xpst.content import (
    IG_GRAPH_API_IMAGE_NEEDS_URL_CODE,
    IG_GRAPH_API_IMAGE_NEEDS_URL_REQUIREMENT,
    ContentRequest,
    ContentType,
    media_transport_blocker,
)
from xpst.platforms.instagram import InstagramUploader
from xpst.services.post_preflight import PostPlanRequest, PostPreflightService
from xpst.services.route_plan import UNSUPPORTED_FORMAT, build_route_plan

if TYPE_CHECKING:
    from pathlib import Path


def _jpeg_bytes(width: int, height: int) -> bytes:
    """A JPEG with a valid SOI/SOF0/EOI header, carrying ``width`` x ``height``."""
    app0 = b"\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00"
    sof0 = (
        b"\xff\xc0"
        + (17).to_bytes(2, "big")
        + bytes([8])
        + height.to_bytes(2, "big")
        + width.to_bytes(2, "big")
        + bytes([3, 1, 0x11, 0, 2, 0x11, 1, 3, 0x11, 1])
    )
    return b"\xff\xd8" + app0 + sof0 + b"\xff\xd9"


def _photo(tmp_path: Path) -> Path:
    photo = tmp_path / "photo.jpg"
    photo.write_bytes(_jpeg_bytes(1080, 1080))
    return photo


def _video(tmp_path: Path) -> Path:
    clip = tmp_path / "clip.mp4"
    clip.write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"\x00" * 64)
    return clip


def _config(tmp_path: Path, *, auth_mode: str) -> XPSTConfig:
    config = XPSTConfig(config_dir=str(tmp_path / "state"))
    for name in ("youtube", "x", "instagram", "tiktok", "threads"):
        getattr(config, name).enabled = name == "instagram"
    config.instagram.auth_mode = auth_mode
    if auth_mode == "graph_api":
        config.instagram.graph_access_token = "local-test-token"
        config.instagram.graph_ig_user_id = "1"
    else:
        session = tmp_path / "instagram-session.json"
        session.write_text("{}", encoding="utf-8")
        config.instagram.session_file = str(session)
    return config


def _plan(config: XPSTConfig, media: Path) -> Any:
    return PostPreflightService(config).plan(
        PostPlanRequest(
            media_paths=(media,),
            target_platforms=("instagram",),
            base_caption="caption",
            config=config,
            include_transform=False,
            check_loudness=False,
        )
    ).platforms["instagram"]


def _route(config: XPSTConfig, media: Path) -> Any:
    return build_route_plan(
        config,
        media_paths=[str(media)],
        caption="caption",
        requested=["instagram"],
        include_transform=False,
        include_readiness=False,
    ).destination("instagram")


# ── The declaration ─────────────────────────────────────────────────────────


def test_the_graph_uploader_and_the_preview_share_one_code_and_wording() -> None:
    """The stable code and requirement are declared once, in xpst.content."""
    assert IG_GRAPH_API_IMAGE_NEEDS_URL_CODE == "IG_GRAPH_API_IMAGE_NEEDS_URL"
    assert "public image URL" in IG_GRAPH_API_IMAGE_NEEDS_URL_REQUIREMENT
    assert "session" in IG_GRAPH_API_IMAGE_NEEDS_URL_REQUIREMENT


def test_the_blocker_is_conditional_on_the_configured_auth_mode(tmp_path: Path) -> None:
    photo = _photo(tmp_path)
    graph = _config(tmp_path, auth_mode="graph_api")
    session = _config(tmp_path, auth_mode="session")

    issue = media_transport_blocker("instagram", [photo], config=graph)
    assert issue is not None
    assert issue.code == IG_GRAPH_API_IMAGE_NEEDS_URL_CODE
    assert issue.message == IG_GRAPH_API_IMAGE_NEEDS_URL_REQUIREMENT
    assert issue.platform == "instagram"

    assert media_transport_blocker("instagram", [photo], config=session) is None
    # A local video is uploadable on either path.
    video = _video(tmp_path)
    assert media_transport_blocker("instagram", [video], config=graph) is None
    assert media_transport_blocker("instagram", [video], config=session) is None
    # A public image URL is what the Graph path takes.
    assert media_transport_blocker("instagram", ["https://cdn.example.com/photo.jpg"], config=graph) is None
    # Without a config the per-modality rule cannot be decided.
    assert media_transport_blocker("instagram", [photo]) is None


# ── The preview ─────────────────────────────────────────────────────────────


def test_the_preflight_refuses_a_local_instagram_image_on_the_graph_path(tmp_path: Path) -> None:
    photo = _photo(tmp_path)
    plan = _plan(_config(tmp_path, auth_mode="graph_api"), photo)

    codes = [issue.code for issue in plan.hard_blockers]
    assert IG_GRAPH_API_IMAGE_NEEDS_URL_CODE in codes, codes
    issue = next(issue for issue in plan.hard_blockers if issue.code == IG_GRAPH_API_IMAGE_NEEDS_URL_CODE)
    assert issue.message == IG_GRAPH_API_IMAGE_NEEDS_URL_REQUIREMENT
    assert issue.media_path == str(photo)
    assert plan.ready is False


def test_the_preflight_accepts_a_local_instagram_image_on_the_session_path(tmp_path: Path) -> None:
    photo = _photo(tmp_path)
    plan = _plan(_config(tmp_path, auth_mode="session"), photo)

    codes = [issue.code for issue in plan.hard_blockers]
    assert IG_GRAPH_API_IMAGE_NEEDS_URL_CODE not in codes, codes
    assert plan.ready is True, codes


def test_the_preflight_accepts_a_local_instagram_video_on_the_graph_path(tmp_path: Path) -> None:
    video = _video(tmp_path)
    plan = _plan(_config(tmp_path, auth_mode="graph_api"), video)

    codes = [issue.code for issue in plan.hard_blockers]
    assert IG_GRAPH_API_IMAGE_NEEDS_URL_CODE not in codes, codes


def test_the_route_plan_refuses_a_local_instagram_image_on_the_graph_path(tmp_path: Path) -> None:
    photo = _photo(tmp_path)
    destination = _route(_config(tmp_path, auth_mode="graph_api"), photo)

    assert destination is not None
    assert destination.state == UNSUPPORTED_FORMAT
    assert destination.will_post is False
    assert any(blocker["code"] == IG_GRAPH_API_IMAGE_NEEDS_URL_CODE for blocker in destination.blockers)
    assert IG_GRAPH_API_IMAGE_NEEDS_URL_REQUIREMENT in destination.reason


def test_the_route_plan_accepts_a_local_instagram_image_on_the_session_path(tmp_path: Path) -> None:
    photo = _photo(tmp_path)
    destination = _route(_config(tmp_path, auth_mode="session"), photo)

    assert destination is not None
    assert destination.state == "posted"
    assert destination.will_post is True


def test_the_route_plan_accepts_a_local_instagram_video_on_the_graph_path(tmp_path: Path) -> None:
    video = _video(tmp_path)
    destination = _route(_config(tmp_path, auth_mode="graph_api"), video)

    assert destination is not None
    assert destination.state == "posted"
    assert destination.will_post is True


# ── The verdict matches what the uploader actually does ─────────────────────


def test_the_preview_verdict_matches_the_graph_uploaders_refusal(tmp_path: Path, monkeypatch: Any) -> None:
    """The plan's code and wording are the uploader's own, called for real."""
    photo = _photo(tmp_path)
    config = _config(tmp_path, auth_mode="graph_api")
    plan = _plan(config, photo)
    issue = next(issue for issue in plan.hard_blockers if issue.code == IG_GRAPH_API_IMAGE_NEEDS_URL_CODE)

    network_calls: list[tuple[object, ...]] = []
    monkeypatch.setattr("httpx.AsyncClient", lambda *args, **kwargs: network_calls.append(args))
    result = asyncio.run(InstagramUploader(config).upload_image(photo, "caption"))

    assert result.success is False
    assert result.retryable is False
    assert network_calls == [], "the refusal must happen before any network call"
    assert result.error == f"{issue.code}: {issue.message}"


def test_the_typed_request_still_reaches_the_uploader_which_refuses_it(tmp_path: Path) -> None:
    """validate_content_request is config-free; the uploader owns the refusal."""
    photo = _photo(tmp_path)
    request = ContentRequest(
        content_type=ContentType.IMAGE,
        media=(str(photo),),
        text="caption",
        platforms=("instagram",),
    )
    # No config is available to the pure validator, so it does not invent the
    # auth-mode-dependent refusal; the Graph uploader refuses with the same code.
    from xpst.content import validate_content_request

    assert [issue.code for issue in validate_content_request(request)] == []
