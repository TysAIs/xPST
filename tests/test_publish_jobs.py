"""The unified publish job model: request validation, state machine, caps, ledger.

These tests exercise the boundary a user or an agent hits — the ``xpst_publish_job``
arguments and the documents it answers — rather than the internals. Every
fixture is a fictional identity (``example.com``, ``alice``) and every path is a
scratch directory, so nothing here touches a real profile or a real account.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

import pytest

from xpst import publish_jobs as jobs
from xpst.config import XPSTConfig
from xpst.content import ContentType

HOUR_MS = 60 * 60 * 1000
NOW = 1_800_000_000_000


@pytest.fixture()
def config(tmp_path: Path) -> XPSTConfig:
    """A config whose profile is a scratch directory with no ledger."""
    cfg = XPSTConfig()
    cfg.config_dir = str(tmp_path)
    return cfg


def text_request(*targets: str, caption: str = "hello from a fixture") -> dict:
    return {
        "action": "create",
        "content": {"content_type": "text", "caption": caption},
        "targets": list(targets),
    }


# ── Request validation ────────────────────────────────────────────────────


def test_a_text_post_to_x_creates_a_queued_job(config: XPSTConfig) -> None:
    payload = jobs.dispatch(config, text_request("x"), now_ms=NOW)
    assert payload["ok"] is True
    job = payload["job"]
    assert job["state"] == jobs.QUEUED
    assert job["targets"][0]["destination"] == "x"
    assert job["targets"][0]["caption"] == "hello from a fixture"
    assert job["pending"] == ["x"]
    assert payload["caps"][0]["verdict"] == "allow"


def test_an_unknown_destination_is_refused_by_name(config: XPSTConfig) -> None:
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, text_request("myspace"), now_ms=NOW)
    payload = caught.value.to_payload()
    assert payload["error"] == "JOB_REQUEST_INVALID"
    codes = [row["code"] for row in payload["refusals"]]
    assert "UNKNOWN_DESTINATION" in codes
    assert "myspace" in payload["refusals"][0]["message"]


def test_a_content_type_the_destination_cannot_publish_is_refused(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "text", "caption": "hello"},
        "targets": ["youtube"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    refusal = caught.value.to_payload()["refusals"][0]
    assert refusal["code"] == "content_type.unsupported"
    assert "YouTube" in refusal["message"]
    assert "video" in refusal["message"]


def test_an_over_limit_caption_is_refused_with_the_number(config: XPSTConfig) -> None:
    request = text_request("x", caption="a" * 281)
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    refusal = caught.value.to_payload()["refusals"][0]
    assert refusal["code"] == "CAPTION_TOO_LONG"
    assert "280" in refusal["message"]
    assert "281" in refusal["message"]


def test_a_per_destination_caption_can_fit_where_the_shared_one_does_not(
    config: XPSTConfig,
) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "text", "caption": "a" * 281},
        "targets": [{"destination": "x", "caption": "short"}],
    }
    payload = jobs.dispatch(config, request, now_ms=NOW)
    assert payload["job"]["targets"][0]["caption"] == "short"


def test_a_disabled_destination_is_refused_as_disabled(config: XPSTConfig) -> None:
    config.x.enabled = False
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, text_request("x"), now_ms=NOW)
    refusal = caught.value.to_payload()["refusals"][0]
    assert refusal["code"] == "PLATFORM_DISABLED"


def test_a_local_file_for_a_public_url_destination_is_refused(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {
            "content_type": "video",
            "caption": "hello",
            "media": ["/tmp/clip.mp4"],
        },
        "targets": ["threads"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    refusal = caught.value.to_payload()["refusals"][0]
    assert refusal["code"] == "content_type.media_transport"


def test_a_request_that_publishes_nowhere_creates_nothing(config: XPSTConfig) -> None:
    with pytest.raises(jobs.JobError):
        jobs.dispatch(config, text_request("youtube"), now_ms=NOW)
    assert jobs.JobLedger(config.config_dir).jobs() == []


def test_a_partial_request_creates_a_job_for_the_accepted_targets(config: XPSTConfig) -> None:
    payload = jobs.dispatch(config, text_request("x", "youtube"), now_ms=NOW)
    assert [row["destination"] for row in payload["job"]["targets"]] == ["x"]
    assert payload["rejected"][0]["destination"] == "youtube"


def test_a_duplicate_target_is_refused(config: XPSTConfig) -> None:
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, text_request("x", "x"), now_ms=NOW)
    assert caught.value.to_payload()["refusals"][0]["code"] == "DUPLICATE_TARGET"


def test_an_empty_target_list_is_refused(config: XPSTConfig) -> None:
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, text_request(), now_ms=NOW)
    assert caught.value.to_payload()["refusals"][0]["code"] == "NO_TARGETS"


def test_a_carousel_needs_two_items(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "carousel", "caption": "hi", "media": ["/tmp/a.jpg"]},
        "targets": ["x"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert caught.value.to_payload()["refusals"][0]["code"] == "MEDIA_REQUIRED"


def test_a_text_post_with_media_is_refused(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "text", "caption": "hi", "media": ["/tmp/a.jpg"]},
        "targets": ["x"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert caught.value.to_payload()["refusals"][0]["code"] == "MEDIA_UNEXPECTED"


def test_a_private_request_to_a_destination_that_cannot_honour_it_is_advised_not_refused(
    config: XPSTConfig,
) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "text", "caption": "hello"},
        "targets": [{"destination": "x", "visibility": "private"}],
    }
    payload = jobs.dispatch(config, request, now_ms=NOW)
    target = payload["job"]["targets"][0]
    assert target["visibility"] == "public"
    assert target["advisories"]


# ── State machine ─────────────────────────────────────────────────────────


def test_the_transition_table_is_the_documented_one() -> None:
    assert jobs.TRANSITIONS[jobs.QUEUED] == frozenset(
        {jobs.SCHEDULED, jobs.PUBLISHING, jobs.CANCELLED}
    )
    assert jobs.TRANSITIONS[jobs.PUBLISHED] == frozenset()
    assert jobs.TRANSITIONS[jobs.CANCELLED] == frozenset()
    # A failed job is retryable; a published one is not.
    assert jobs.PUBLISHING in jobs.TRANSITIONS[jobs.FAILED]
    # A retry that succeeds settles straight to published.
    assert jobs.PUBLISHED in jobs.TRANSITIONS[jobs.FAILED]
    assert jobs.PUBLISHING not in jobs.TRANSITIONS[jobs.PUBLISHED]


def test_an_illegal_transition_raises_and_leaves_the_state_alone() -> None:
    job = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[],
        now_ms=NOW,
    )
    job.transition(jobs.PUBLISHING, NOW + 1)
    job.transition(jobs.PUBLISHED, NOW + 2)
    with pytest.raises(jobs.TransitionError):
        job.transition(jobs.PUBLISHING, NOW + 3)
    assert job.state == jobs.PUBLISHED
    assert job.updated_ms == NOW + 2


def test_a_partial_publish_is_failed_not_published() -> None:
    job = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[{"destination": "x"}, {"destination": "bluesky"}],
        now_ms=NOW,
    )
    job.transition(jobs.PUBLISHING, NOW + 1)
    job.settle(
        {
            "destination": "x",
            "settled_ms": NOW + 2,
            "evidence": {"kind": "published", "destination": "x", "post_id": "1"},
        },
        NOW + 2,
    )
    assert job.state == jobs.PUBLISHING
    job.settle(
        {
            "destination": "bluesky",
            "settled_ms": NOW + 3,
            "error": {"destination": "bluesky", "message": "rate limited", "retryable": True},
        },
        NOW + 3,
    )
    assert job.state == jobs.FAILED
    assert job.errors()[0]["message"] == "rate limited"


def test_a_retry_that_succeeds_publishes_the_job() -> None:
    """A failed job's retry settles without an explicit transition.

    `failed -> published` is the legal move: the failure is resolved, not
    re-entered. Without it a retry that succeeds raises `TransitionError` and the
    job is stuck failed forever.
    """
    job = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[{"destination": "x"}],
        now_ms=NOW,
    )
    job.transition(jobs.PUBLISHING, NOW + 1)
    job.settle(
        {
            "destination": "x",
            "settled_ms": NOW + 2,
            "error": {"destination": "x", "message": "boom", "retryable": True},
        },
        NOW + 2,
    )
    assert job.state == jobs.FAILED
    job.settle(
        {
            "destination": "x",
            "settled_ms": NOW + 3,
            "evidence": {"kind": "published", "destination": "x", "post_id": "1"},
        },
        NOW + 3,
    )
    assert job.state == jobs.PUBLISHED


def test_a_confirmed_publish_is_never_overwritten_by_a_later_failure() -> None:
    job = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[{"destination": "x"}],
        now_ms=NOW,
    )
    job.transition(jobs.PUBLISHING, NOW + 1)
    job.settle(
        {
            "destination": "x",
            "settled_ms": NOW + 2,
            "evidence": {"kind": "published", "destination": "x", "post_id": "1"},
        },
        NOW + 2,
    )
    assert job.state == jobs.PUBLISHED
    job.settle(
        {
            "destination": "x",
            "settled_ms": NOW + 3,
            "error": {"destination": "x", "message": "boom", "retryable": True},
        },
        NOW + 3,
    )
    assert job.state == jobs.PUBLISHED
    assert len(job.outcomes) == 1
    assert job.outcomes[0]["evidence"] is not None


# ── Caps ──────────────────────────────────────────────────────────────────


def test_the_operator_cap_wins_and_zero_means_no_cap() -> None:
    assert jobs.effective_cap("x", 2) == 2
    assert jobs.effective_cap("x", 0) is None
    assert jobs.effective_cap("x", -1) is None
    assert jobs.effective_cap("x", None) == 10  # CONSERVATIVE_DAILY_LIMITS["x"]


def test_the_window_is_rolling_and_excludes_the_exact_boundary() -> None:
    publishes = [NOW - jobs.DAY_MS, NOW - HOUR_MS, NOW - 2 * HOUR_MS]
    assert jobs.used_in_window(publishes, NOW) == 2


def test_a_future_instant_is_counted_not_dropped() -> None:
    assert jobs.used_in_window([NOW + HOUR_MS], NOW) == 1


def test_at_the_cap_defers_to_the_instant_the_oldest_leaves() -> None:
    oldest = NOW - 20 * HOUR_MS
    decision = jobs.cap_decision("x", NOW, [oldest, NOW - HOUR_MS], configured=2)
    assert decision["verdict"] == "defer"
    assert decision["until_ms"] == oldest + jobs.DAY_MS
    assert decision["used"] == 2


def test_a_cap_defers_a_job_in_the_scheduler_path(config: XPSTConfig) -> None:
    """The cap is enforced where the scheduler asks, and it defers, never drops."""
    ledger = jobs.JobLedger(config.config_dir)
    job = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[{"destination": "x", "caption": "hi", "route": "api"}],
        now_ms=NOW,
    )
    ledger.insert(job)
    # Spend the whole configured cap.
    config.rate_limits.x = 1
    def spend_the_cap(row: jobs.Job) -> None:
        # A publish is claimed before it settles: `queued -> published` is not a
        # legal move, which is the double-post guard.
        row.transition(jobs.PUBLISHING, NOW - HOUR_MS)
        row.settle(
            {
                "destination": "x",
                "settled_ms": NOW - HOUR_MS,
                "evidence": {"kind": "published", "destination": "x", "post_id": "1"},
            },
            NOW - HOUR_MS,
        )

    ledger.update_job(job.id, spend_the_cap)
    second = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[{"destination": "x", "caption": "hi", "route": "api"}],
        now_ms=NOW,
    )
    ledger.insert(second)

    payload = jobs.dispatch(config, {"action": "status", "job_id": second.id}, now_ms=NOW)
    cap = payload["caps"][0]
    assert cap["verdict"] == "defer"
    assert cap["until_ms"] == NOW - HOUR_MS + jobs.DAY_MS
    # The job is still queued: a cap defers, it never drops.
    assert payload["job"]["state"] == jobs.QUEUED


# ── Ledger ────────────────────────────────────────────────────────────────


def test_an_absent_ledger_is_empty_and_a_read_creates_nothing(config: XPSTConfig) -> None:
    ledger = jobs.JobLedger(config.config_dir)
    assert ledger.jobs() == []
    assert not ledger.path.exists()


def test_a_corrupt_ledger_fails_closed(config: XPSTConfig) -> None:
    ledger = jobs.JobLedger(config.config_dir)
    ledger.path.write_text("{not json", encoding="utf-8")
    with pytest.raises(jobs.LedgerError):
        ledger.jobs()
    assert ledger.path.read_text(encoding="utf-8") == "{not json"


def test_an_unknown_schema_version_is_refused(config: XPSTConfig) -> None:
    ledger = jobs.JobLedger(config.config_dir)
    ledger.path.write_text(json.dumps({"version": 99, "jobs": []}), encoding="utf-8")
    with pytest.raises(jobs.LedgerError):
        ledger.jobs()


def test_a_job_round_trips_through_the_ledger(config: XPSTConfig) -> None:
    payload = jobs.dispatch(config, text_request("x"), now_ms=NOW)
    job_id = payload["job"]["id"]
    read = jobs.dispatch(config, {"action": "status", "job_id": job_id}, now_ms=NOW)
    assert read["job"]["id"] == job_id
    assert read["job"]["content"]["caption"] == "hello from a fixture"


def test_list_returns_the_queue_oldest_first(config: XPSTConfig) -> None:
    first = jobs.dispatch(config, text_request("x"), now_ms=NOW)["job"]["id"]
    second = jobs.dispatch(config, text_request("threads"), now_ms=NOW + 1)["job"]["id"]
    payload = jobs.dispatch(config, {"action": "list"}, now_ms=NOW + 2)
    assert payload["count"] == 2
    assert [row["job"]["id"] for row in payload["jobs"]] == [first, second]


def test_list_filters_by_state(config: XPSTConfig) -> None:
    jobs.dispatch(config, text_request("x"), now_ms=NOW)
    payload = jobs.dispatch(config, {"action": "list", "state": "published"}, now_ms=NOW)
    assert payload["count"] == 0


def test_cancel_moves_a_queued_job_to_cancelled(config: XPSTConfig) -> None:
    job_id = jobs.dispatch(config, text_request("x"), now_ms=NOW)["job"]["id"]
    payload = jobs.dispatch(config, {"action": "cancel", "job_id": job_id}, now_ms=NOW + 1)
    assert payload["job"]["state"] == jobs.CANCELLED


def test_cancel_refuses_a_published_job(config: XPSTConfig) -> None:
    job_id = jobs.dispatch(config, text_request("x"), now_ms=NOW)["job"]["id"]
    ledger = jobs.JobLedger(config.config_dir)

    def publish(job: jobs.Job) -> None:
        job.transition(jobs.PUBLISHING, NOW + 1)
        job.settle(
            {
                "destination": "x",
                "settled_ms": NOW + 2,
                "evidence": {"kind": "published", "destination": "x", "post_id": "1"},
            },
            NOW + 2,
        )

    ledger.update_job(job_id, publish)
    with pytest.raises(jobs.LedgerError):
        jobs.dispatch(config, {"action": "cancel", "job_id": job_id}, now_ms=NOW + 3)


def test_an_unknown_job_id_is_a_named_error(config: XPSTConfig) -> None:
    with pytest.raises(jobs.LedgerError) as caught:
        jobs.dispatch(config, {"action": "status", "job_id": "nope"}, now_ms=NOW)
    assert caught.value.code == "JOB_UNKNOWN"


def test_an_unknown_action_is_refused(config: XPSTConfig) -> None:
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, {"action": "explode"}, now_ms=NOW)
    assert "explode" in caught.value.message


def test_a_scheduled_request_starts_scheduled(config: XPSTConfig) -> None:
    request = text_request("x")
    request["schedule"] = {"mode": "at", "at_ms": NOW + HOUR_MS}
    payload = jobs.dispatch(config, request, now_ms=NOW)
    assert payload["job"]["state"] == jobs.SCHEDULED
    assert payload["job"]["scheduled_for_ms"] == NOW + HOUR_MS


def test_due_returns_queued_and_past_scheduled_jobs(config: XPSTConfig) -> None:
    queued = jobs.dispatch(config, text_request("x"), now_ms=NOW)["job"]["id"]
    future = text_request("threads")
    future["schedule"] = {"mode": "at", "at_ms": NOW + 10 * HOUR_MS}
    jobs.dispatch(config, future, now_ms=NOW)
    due = [job.id for job in jobs.JobLedger(config.config_dir).due(NOW + HOUR_MS)]
    assert due == [queued]


@pytest.mark.skipif(
    sys.platform == "win32",
    reason="POSIX mode bits; Windows uses ACLs (the profile dir is user-scoped)",
)
def test_the_ledger_is_written_owner_only(config: XPSTConfig) -> None:
    """The ledger carries captions and media paths, so it is owner-only.

    Windows has no POSIX mode bits (`os.chmod` only toggles read-only and a
    writable file reports 0o666), so the assertion is Unix-only — the same
    convention `tests/test_credentials.py` uses for the credential files.
    """
    jobs.dispatch(config, text_request("x"), now_ms=NOW)
    mode = jobs.JobLedger(config.config_dir).path.stat().st_mode & 0o777
    assert mode == 0o600


def test_content_type_is_the_canonical_vocabulary() -> None:
    content = jobs._parse_content({"content_type": "reel", "caption": "hi"})
    assert content.content_type is ContentType.VIDEO


# ── Remaining request shapes ──────────────────────────────────────────────


def test_a_thread_is_refused_as_unsupported(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "thread", "caption": "one"},
        "targets": ["x"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert caught.value.to_payload()["refusals"][0]["code"] == "content_type.unsupported"


def test_more_media_than_one_post_carries_is_refused(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {
            "content_type": "carousel",
            "caption": "hi",
            "media": [f"/tmp/{index}.jpg" for index in range(11)],
        },
        "targets": ["x"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert caught.value.to_payload()["refusals"][0]["code"] == "TOO_MANY_MEDIA"


def test_an_empty_text_post_is_refused(config: XPSTConfig) -> None:
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, text_request("x", caption="   "), now_ms=NOW)
    assert caught.value.to_payload()["refusals"][0]["code"] == "CAPTION_REQUIRED"


def test_a_video_post_needs_exactly_one_media_item(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "video", "caption": "hi"},
        "targets": ["x"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert caught.value.to_payload()["refusals"][0]["code"] == "MEDIA_REQUIRED"


def test_a_public_url_media_item_is_accepted_where_the_destination_fetches_media(
    config: XPSTConfig,
) -> None:
    request = {
        "action": "create",
        "content": {
            "content_type": "video",
            "caption": "hi",
            "media": [{"kind": "public_url", "url": "https://example.com/clip.mp4"}],
        },
        "targets": ["threads"],
    }
    payload = jobs.dispatch(config, request, now_ms=NOW)
    assert payload["job"]["content"]["media"][0]["kind"] == "public_url"


def test_a_media_object_without_its_location_is_refused(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "video", "caption": "hi", "media": [{"kind": "local"}]},
        "targets": ["x"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "path" in caught.value.message


def test_a_media_item_of_the_wrong_type_is_refused(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "video", "caption": "hi", "media": [42]},
        "targets": ["x"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "media item" in caught.value.message


def test_a_target_of_the_wrong_type_is_refused(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "text", "caption": "hi"},
        "targets": [42],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "target" in caught.value.message


def test_a_target_object_without_a_destination_is_refused(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "text", "caption": "hi"},
        "targets": [{"caption": "short"}],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "destination" in caught.value.message


def test_a_schedule_at_without_an_instant_is_refused(config: XPSTConfig) -> None:
    request = text_request("x")
    request["schedule"] = {"mode": "at"}
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "at_ms" in caught.value.message


def test_an_unknown_schedule_string_is_refused(config: XPSTConfig) -> None:
    request = text_request("x")
    request["schedule"] = "whenever"
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "whenever" in caught.value.message


def test_a_schedule_of_the_wrong_type_is_refused(config: XPSTConfig) -> None:
    request = text_request("x")
    request["schedule"] = 42
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "schedule" in caught.value.message


def test_next_free_slot_is_a_queued_job(config: XPSTConfig) -> None:
    request = text_request("x")
    request["schedule"] = "next_free_slot"
    payload = jobs.dispatch(config, request, now_ms=NOW)
    assert payload["job"]["state"] == jobs.QUEUED


def test_a_non_string_caption_is_refused(config: XPSTConfig) -> None:
    request = {
        "action": "create",
        "content": {"content_type": "text", "caption": 42},
        "targets": ["x"],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "caption" in caught.value.message


def test_a_missing_content_type_is_refused(config: XPSTConfig) -> None:
    request = {"action": "create", "content": {"caption": "hi"}, "targets": ["x"]}
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "content_type" in caught.value.message


def test_a_content_that_is_not_an_object_is_refused(config: XPSTConfig) -> None:
    request = {"action": "create", "content": "hi", "targets": ["x"]}
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "content" in caught.value.message


def test_a_missing_targets_list_is_refused(config: XPSTConfig) -> None:
    request = {"action": "create", "content": {"content_type": "text", "caption": "hi"}}
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert "targets" in caught.value.message


def test_a_status_call_without_an_id_is_refused(config: XPSTConfig) -> None:
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, {"action": "status"}, now_ms=NOW)
    assert "job_id" in caught.value.message


def test_a_list_filter_with_an_unknown_state_is_refused(config: XPSTConfig) -> None:
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, {"action": "list", "state": "exploded"}, now_ms=NOW)
    assert "exploded" in caught.value.message


def test_the_ledger_path_is_the_config_dir(config: XPSTConfig) -> None:
    assert jobs.ledger_path(config) == Path(config.config_dir) / jobs.LEDGER_FILE_NAME


def test_a_ledger_that_cannot_be_read_is_a_named_error(config: XPSTConfig) -> None:
    ledger = jobs.JobLedger(config.config_dir)
    # A directory where the file should be: reading it raises OSError, which must
    # surface as a ledger error rather than a traceback.
    ledger.path.mkdir(parents=True)
    with pytest.raises(jobs.LedgerError) as caught:
        ledger.jobs()
    assert caught.value.code == "JOB_LEDGER_IO"


def test_a_ledger_past_the_size_limit_is_refused(config: XPSTConfig) -> None:
    ledger = jobs.JobLedger(config.config_dir)
    ledger.path.write_text("x" * (jobs.MAX_LEDGER_BYTES + 1), encoding="utf-8")
    with pytest.raises(jobs.LedgerError) as caught:
        ledger.jobs()
    assert caught.value.code == "JOB_LEDGER_UNREADABLE"


def test_a_job_that_is_already_present_is_not_overwritten(config: XPSTConfig) -> None:
    ledger = jobs.JobLedger(config.config_dir)
    job = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[],
        now_ms=NOW,
        job_id="fixed",
    )
    ledger.insert(job)
    with pytest.raises(jobs.LedgerError) as caught:
        ledger.insert(job)
    assert caught.value.code == "JOB_ILLEGAL_STATE"


def test_updating_an_unknown_job_is_a_named_error(config: XPSTConfig) -> None:
    ledger = jobs.JobLedger(config.config_dir)
    with pytest.raises(jobs.LedgerError) as caught:
        ledger.update_job("nope", lambda job: None)
    assert caught.value.code == "JOB_UNKNOWN"


def test_a_job_round_trips_its_schedule_and_wait_reason(config: XPSTConfig) -> None:
    ledger = jobs.JobLedger(config.config_dir)
    job = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[],
        now_ms=NOW,
        job_id="scheduled",
    )
    job.state = jobs.SCHEDULED
    job.scheduled_for_ms = NOW + HOUR_MS
    job.wait_reason = "daily cap"
    ledger.insert(job)
    read = ledger.get("scheduled")
    assert read.scheduled_for_ms == NOW + HOUR_MS
    assert read.wait_reason == "daily cap"
    assert read.to_dict()["wait_reason"] == "daily cap"


def test_a_destination_with_no_envelope_is_reported_unknown(config: XPSTConfig) -> None:
    ledger = jobs.JobLedger(config.config_dir)
    job = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[{"destination": "thirdparty", "caption": "hi", "route": "api"}],
        now_ms=NOW,
    )
    ledger.insert(job)
    payload = jobs.dispatch(config, {"action": "status", "job_id": job.id}, now_ms=NOW)
    assert payload["caps"][0]["verdict"] == "unknown"


def test_a_job_error_renders_its_refusals() -> None:
    error = jobs.JobError(
        "JOB_REQUEST_INVALID",
        "nothing was created",
        refusals=[{"code": "NO_TARGETS", "destination": "", "message": "none"}],
    )
    payload = error.to_payload()
    assert payload["ok"] is False
    assert payload["refusals"][0]["code"] == "NO_TARGETS"


def test_the_clock_override_is_honoured(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("XPST_JOB_NOW_MS", "1234")
    assert jobs._env_now_ms() == 1234
    monkeypatch.setenv("XPST_JOB_NOW_MS", "not-a-number")
    assert jobs._env_now_ms() > 0


def test_a_media_source_renders_its_own_key() -> None:
    """A local source renders under `path`, a URL source under `url`.

    The local path is normalised through `Path(...).expanduser()`, so the
    expected value is built the same way rather than hardcoded — on Windows that
    turns `/tmp/a.mp4` into `\\tmp\\a.mp4`, and the assertion must not pin the
    host's separator.
    """
    local = jobs.MediaSource.local("/tmp/a.mp4")
    assert local.to_dict() == {"kind": "local", "path": str(Path("/tmp/a.mp4"))}
    assert jobs.MediaSource.public_url("https://example.com/a.mp4").to_dict() == {
        "kind": "public_url",
        "url": "https://example.com/a.mp4",
    }


def test_the_content_constructors_build_the_canonical_shapes() -> None:
    assert jobs.Content.text("hi").content_type is ContentType.TEXT
    assert jobs.Content.media_post(ContentType.VIDEO, "/tmp/a.mp4", "hi").media[0].kind == "local"
    carousel = jobs.Content.carousel(["/tmp/a.jpg", "/tmp/b.jpg"], "hi")
    assert carousel.content_type is ContentType.CAROUSEL
    assert len(carousel.media) == 2


def test_a_declared_but_unimplemented_destination_is_refused(
    config: XPSTConfig, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A destination with no implemented content type is refused as unimplemented.

    The capability table is the authority; this pins the branch by giving the
    validator a profile with no implemented types, so the refusal cannot
    silently become "unsupported content type".
    """
    from dataclasses import replace

    from xpst.content import DESTINATION_CONTENT_PROFILES

    empty = replace(DESTINATION_CONTENT_PROFILES["x"], support=())
    monkeypatch.setitem(DESTINATION_CONTENT_PROFILES, "x", empty)
    request = jobs.PublishRequest(
        content=jobs.Content.text("hi"), targets=[jobs.PublishTarget(destination="x")]
    )
    validation = jobs.validate(request, jobs._capabilities(config))
    assert validation["rejected"][0]["refusal"]["code"] == "DESTINATION_NOT_IMPLEMENTED"


def test_a_visibility_the_route_cannot_honour_is_refused(config: XPSTConfig) -> None:
    """TikTok's inbox-draft route publishes nothing, so a private request is refused.

    The route is chosen by the visibility registry from the account's own
    ``draft_mode``; ``always`` is the one setting that routes every post to the
    draft path, which has no visibility control at all.
    """
    config.tiktok.draft_mode = "always"
    config.tiktok.enabled = True
    request = {
        "action": "create",
        "content": {"content_type": "video", "caption": "hi", "media": ["/tmp/clip.mp4"]},
        "targets": [{"destination": "tiktok", "visibility": "private"}],
    }
    with pytest.raises(jobs.JobError) as caught:
        jobs.dispatch(config, request, now_ms=NOW)
    assert caught.value.to_payload()["refusals"][0]["code"] == "VISIBILITY_UNAVAILABLE"


def test_a_missing_credential_is_an_advisory_not_a_refusal(config: XPSTConfig) -> None:
    """An enabled destination with no credential still validates; the attempt reports it."""
    capabilities = jobs._capabilities(config)
    capabilities["x"].auth_detail = "no credential stored"
    request = jobs.PublishRequest(
        content=jobs.Content.text("hi"), targets=[jobs.PublishTarget(destination="x")]
    )
    validation = jobs.validate(request, capabilities)
    assert validation["accepted"][0]["advisories"] == ["no credential stored"]


def test_a_cancelled_job_keeps_its_state_when_settled(config: XPSTConfig) -> None:
    job = jobs.Job.create(
        jobs.PublishRequest(content=jobs.Content.text("hi"), targets=[]),
        accepted=[{"destination": "x"}],
        now_ms=NOW,
    )
    job.transition(jobs.CANCELLED, NOW + 1)
    job.settle(
        {
            "destination": "x",
            "settled_ms": NOW + 2,
            "evidence": {"kind": "published", "destination": "x", "post_id": "1"},
        },
        NOW + 2,
    )
    assert job.state == jobs.CANCELLED
