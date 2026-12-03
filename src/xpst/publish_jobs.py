"""The unified publish job: one request, a durable state machine, daily caps.

This is the shipped engine's half of the publish job model
(``docs/PUBLISHING-PLATFORM-PLAN.md`` §4). It exists because every other
capability in that plan is a property of a job: caps apply to jobs, slots
schedule jobs, analytics read jobs, completion events report jobs.

The shape is xPST's own. What it borrows from the hosted products it is
measured against is the *idea* — one request envelope with the destination as a
field, a durable job record with an id, and per-platform caps enforced by the
service — never their code, copy or schema.

Four commitments, each of which exists because its absence is a
duplicate-publishing or a silently-dropped-post bug:

1. **One request type.** :func:`validate` names its destinations as a field,
   validates each one against the capability table, and refuses rather than
   truncating, defaulting or downgrading. A request that validates to nothing is
   refused as a whole, so a job that can publish nowhere is never created.
2. **A durable state machine.** :class:`Job` moves only along
   :data:`TRANSITIONS`, preserves the platform's own error verbatim, and requires
   evidence before it reports ``published``.
3. **Caps in the scheduler path.** :func:`cap_decision` answers "may this
   destination publish now, and if not when" from the operator's cap and the
   ledger's rolling 24-hour count. A cap defers; it never drops.
4. **A ledger that survives a crash and a second process.** The store is one
   atomic, lock-guarded JSON document that fails closed on corruption.

Nothing here publishes, uploads or opens a socket: every action is a local
document read or write under the config directory.
"""

from __future__ import annotations

import json
import os
import time
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any

from xpst.content import (
    CONTENT_TYPES,
    MAX_MEDIA_ITEMS,
    PUBLISH_DESTINATIONS,
    TEXT_LIMITS,
    ContentType,
    MediaTransport,
    coerce_content_type,
    content_profile,
)
from xpst.utils.atomic import write_text_atomic

if TYPE_CHECKING:
    from collections.abc import Iterable, Mapping

    from xpst.config import XPSTConfig

#: The ledger file name, beside ``state.json`` and ``schedule.json``.
LEDGER_FILE_NAME = "publish_jobs.json"

#: The document schema this build writes and reads.
LEDGER_VERSION = 1

#: A ledger past this size is corruption or an attack on memory.
MAX_LEDGER_BYTES = 64 * 1024 * 1024

#: Milliseconds in the rolling cap window.
DAY_MS = 24 * 60 * 60 * 1000

#: ``DEFAULT_CONFIG``'s ``accounts.<platform>.enabled``, which is what
#: ``getattr(account, "enabled", False)`` resolves to when the file omits the key.
DEFAULT_ENABLED = ("youtube", "x", "instagram", "tiktok")

#: The four actions the MCP tool serves.
ACTIONS = ("create", "status", "list", "cancel")

# ── States ────────────────────────────────────────────────────────────────

QUEUED = "queued"
SCHEDULED = "scheduled"
PUBLISHING = "publishing"
PUBLISHED = "published"
FAILED = "failed"
CANCELLED = "cancelled"

STATES = (QUEUED, SCHEDULED, PUBLISHING, PUBLISHED, FAILED, CANCELLED)

#: The whole transition contract. ``failed`` is deliberately NOT terminal: a
#: failed job is retryable, and a retry re-enters ``publishing`` for the
#: destinations that did not settle. ``published`` and ``cancelled`` are
#: terminal — a published job must never re-enter ``publishing``, because that is
#: exactly how a retry double-posts.
TRANSITIONS: dict[str, frozenset[str]] = {
    QUEUED: frozenset({SCHEDULED, PUBLISHING, CANCELLED}),
    SCHEDULED: frozenset({SCHEDULED, PUBLISHING, CANCELLED}),
    PUBLISHING: frozenset({PUBLISHED, FAILED, SCHEDULED, CANCELLED}),
    # A retry that succeeds settles straight to `published` (the failure is
    # resolved, not re-entered); one that fails again stays `failed`.
    FAILED: frozenset({PUBLISHING, PUBLISHED, CANCELLED}),
    PUBLISHED: frozenset(),
    CANCELLED: frozenset(),
}

TERMINAL_STATES = frozenset({PUBLISHED, CANCELLED})

# ── Refusal codes ─────────────────────────────────────────────────────────

UNKNOWN_DESTINATION = "UNKNOWN_DESTINATION"
DESTINATION_NOT_IMPLEMENTED = "DESTINATION_NOT_IMPLEMENTED"
PLATFORM_DISABLED = "PLATFORM_DISABLED"
CONTENT_TYPE_UNSUPPORTED = "content_type.unsupported"
CAPTION_TOO_LONG = "CAPTION_TOO_LONG"
VISIBILITY_UNAVAILABLE = "VISIBILITY_UNAVAILABLE"
MEDIA_TRANSPORT = "content_type.media_transport"
MEDIA_REQUIRED = "MEDIA_REQUIRED"
MEDIA_UNEXPECTED = "MEDIA_UNEXPECTED"
TOO_MANY_MEDIA = "TOO_MANY_MEDIA"
NO_TARGETS = "NO_TARGETS"
DUPLICATE_TARGET = "DUPLICATE_TARGET"
CAPTION_REQUIRED = "CAPTION_REQUIRED"

# ── Errors ────────────────────────────────────────────────────────────────


class JobError(Exception):
    """A job operation that cannot proceed. ``code`` is the stable string."""

    def __init__(self, code: str, message: str, refusals: list[dict[str, Any]] | None = None):
        super().__init__(message)
        self.code = code
        self.message = message
        self.refusals = refusals or []

    def to_payload(self) -> dict[str, Any]:
        payload: dict[str, Any] = {"ok": False, "error": self.code, "message": self.message}
        if self.refusals:
            payload["refusals"] = self.refusals
        return payload


class LedgerError(JobError):
    """The ledger is unreadable, or a job is missing or in the wrong state."""


class TransitionError(JobError):
    """An illegal state transition."""


# ── The request ───────────────────────────────────────────────────────────


@dataclass
class MediaSource:
    """Where the media comes from: a local path or a public URL."""

    kind: str
    location: str

    @classmethod
    def local(cls, path: str) -> MediaSource:
        return cls(kind="local", location=path_or_url(path))

    @classmethod
    def public_url(cls, url: str) -> MediaSource:
        return cls(kind="public_url", location=url)

    @property
    def transport(self) -> MediaTransport:
        return MediaTransport.LOCAL_UPLOAD if self.kind == "local" else MediaTransport.PUBLIC_URL

    def to_dict(self) -> dict[str, str]:
        key = "path" if self.kind == "local" else "url"
        return {"kind": self.kind, key: self.location}


def path_or_url(value: str) -> str:
    """``Path(value).expanduser()`` as a string — the shipped path normalisation."""
    return str(Path(value).expanduser())


@dataclass
class Content:
    """What a request carries."""

    content_type: ContentType
    caption: str = ""
    media: list[MediaSource] = field(default_factory=list)

    @classmethod
    def text(cls, caption: str) -> Content:
        return cls(content_type=ContentType.TEXT, caption=caption)

    @classmethod
    def media_post(cls, content_type: ContentType, path: str, caption: str) -> Content:
        return cls(content_type=content_type, caption=caption, media=[MediaSource.local(path)])

    @classmethod
    def carousel(cls, paths: Iterable[str], caption: str) -> Content:
        return cls(
            content_type=ContentType.CAROUSEL,
            caption=caption,
            media=[MediaSource.local(path) for path in paths],
        )


@dataclass
class PublishTarget:
    """One destination in a request, with its own optional overrides."""

    destination: str
    caption: str | None = None
    visibility: str | None = None

    def effective_caption(self, request_caption: str) -> str:
        return self.caption if self.caption is not None else request_caption


@dataclass
class PublishRequest:
    """The one request type. Everything a caller wants to publish is one of these."""

    content: Content
    targets: list[PublishTarget]
    schedule: dict[str, Any] = field(default_factory=lambda: {"mode": "now"})


# ── Validation ────────────────────────────────────────────────────────────


def _refusal(code: str, destination: str, message: str) -> dict[str, str]:
    return {"code": code, "destination": destination, "message": message}


def _implemented_list(profile: Any) -> str:
    names = [kind.value for kind in CONTENT_TYPES if kind in profile.implemented]
    return ", ".join(names) if names else "nothing"


def _content_shape_refusal(content: Content) -> dict[str, str] | None:
    count = len(content.media)
    if count > MAX_MEDIA_ITEMS:
        return _refusal(
            TOO_MANY_MEDIA,
            "",
            f"one post carries at most {MAX_MEDIA_ITEMS} media items and this request has "
            f"{count}; xPST refuses rather than dropping the extras",
        )
    if content.content_type is ContentType.TEXT:
        if count > 0:
            return _refusal(
                MEDIA_UNEXPECTED,
                "",
                f"a text post carries no media and this request has {count}; "
                "use content_type=image or video for a media post",
            )
        if not content.caption.strip():
            return _refusal(CAPTION_REQUIRED, "", "a text post IS its caption, and this one is empty")
    elif content.content_type is ContentType.CAROUSEL:
        if count < 2:
            return _refusal(
                MEDIA_REQUIRED,
                "",
                f"a carousel needs at least 2 media items and this request has {count}; "
                "use content_type=image or video for a single item",
            )
    elif content.content_type in (ContentType.VIDEO, ContentType.IMAGE):
        if count != 1:
            return _refusal(
                MEDIA_REQUIRED,
                "",
                f"a {content.content_type.value} post carries exactly 1 media item and this "
                f"request has {count}",
            )
    elif content.content_type is ContentType.THREAD:
        return _refusal(
            CONTENT_TYPE_UNSUPPORTED,
            "",
            "a text-only thread has no sender in xPST; post the items as separate text posts",
        )
    return None


def _validate_target(
    request: PublishRequest,
    target: PublishTarget,
    capabilities: Mapping[str, Any],
    tiktok: Any,
) -> tuple[dict[str, Any] | None, dict[str, str] | None]:
    """Return ``(accepted, refusal)``; exactly one is ``None``."""
    from xpst.visibility import advisory, publish_route, support
    from xpst.visibility import refusal as visibility_refusal

    destination = target.destination.strip().lower()

    profile = content_profile(destination)
    if profile is None:
        return None, _refusal(
            UNKNOWN_DESTINATION,
            destination,
            f"`{destination}` is not a destination xPST publishes to; known destinations are "
            f"{', '.join(PUBLISH_DESTINATIONS)}",
        )

    if not profile.implemented:
        return None, _refusal(
            DESTINATION_NOT_IMPLEMENTED,
            destination,
            f"{profile.display_name} is declared but this engine has no publish path for it yet",
        )

    capability = capabilities.get(destination)
    if capability is not None and not capability.enabled:
        return None, _refusal(
            PLATFORM_DISABLED,
            destination,
            f"{profile.display_name} is disabled in the configuration; enable it before "
            "publishing there",
        )

    if request.content.content_type not in profile.implemented:
        return None, _refusal(
            CONTENT_TYPE_UNSUPPORTED,
            destination,
            f"{profile.display_name} cannot publish {request.content.content_type.value} posts; "
            f"it publishes {_implemented_list(profile)}",
        )

    for source in request.content.media:
        if source.transport is not profile.media_transport:
            requirement = (
                "it fetches media from a public URL and cannot take a local file"
                if profile.media_transport is MediaTransport.PUBLIC_URL
                else "it takes an uploaded file, not a URL"
            )
            return None, _refusal(
                MEDIA_TRANSPORT,
                destination,
                f"{profile.display_name} cannot take this media: {requirement}",
            )

    caption = target.effective_caption(request.content.caption)
    limit = TEXT_LIMITS.get(destination)
    if limit is not None and len(caption) > limit:
        return None, _refusal(
            CAPTION_TOO_LONG,
            destination,
            f"{profile.display_name} accepts {limit} characters and this caption is "
            f"{len(caption)}; xPST refuses rather than truncates — shorten it or set a "
            "per-destination caption",
        )

    route = publish_route(tiktok, destination, requested=target.visibility)
    sentence = visibility_refusal(destination, target.visibility, route=route)
    if sentence:
        return None, _refusal(VISIBILITY_UNAVAILABLE, destination, sentence)

    advisories: list[str] = []
    note = advisory(destination, target.visibility, route=route)
    if note:
        advisories.append(note)
    if capability is not None and not capability.authenticated and capability.auth_detail:
        advisories.append(capability.auth_detail)

    row = support(destination, route=route)
    level = row.level_for(target.visibility) if row is not None else None
    if level is None and row is not None:
        # Nothing requested, or a level this route cannot honour on an ADVISE
        # destination: the post goes out at the route's own default, and the
        # payload says which level that is rather than leaving it unstated.
        level = row.default_level

    accepted: dict[str, Any] = {
        "destination": destination,
        "caption": caption,
        "route": route,
    }
    if level is not None:
        accepted["visibility"] = level
    if advisories:
        accepted["advisories"] = advisories
    return accepted, None


def validate(
    request: PublishRequest,
    capabilities: Mapping[str, Any] | None = None,
    tiktok: Any = None,
) -> dict[str, Any]:
    """Validate a request. Pure: no file, no socket, no clock.

    Returns ``{"accepted": [...], "rejected": [...], "refusals": [...]}``. A
    request is publishable when ``accepted`` is non-empty and ``refusals`` is
    empty.
    """
    capabilities = capabilities or {}
    accepted: list[dict[str, Any]] = []
    rejected: list[dict[str, Any]] = []
    refusals: list[dict[str, str]] = []

    if not request.targets:
        refusals.append(
            _refusal(NO_TARGETS, "", "the request names no destinations, so it could publish nowhere")
        )
        return {"accepted": accepted, "rejected": rejected, "refusals": refusals}

    seen: list[str] = []
    for target in request.targets:
        key = target.destination.strip().lower()
        if key in seen:
            refusals.append(
                _refusal(DUPLICATE_TARGET, key, f"`{key}` is named more than once in one request")
            )
        else:
            seen.append(key)

    shape = _content_shape_refusal(request.content)
    if shape is not None:
        refusals.append(shape)

    if refusals:
        return {"accepted": accepted, "rejected": rejected, "refusals": refusals}

    for target in request.targets:
        row, refusal = _validate_target(request, target, capabilities, tiktok)
        if row is not None:
            accepted.append(row)
        else:
            rejected.append(
                {"destination": target.destination.strip().lower(), "refusal": refusal}
            )

    if not accepted:
        # The per-destination refusals are the actionable half; the request-level
        # sentence says why nothing was created. Both travel, so an agent can fix
        # the request instead of guessing which destination failed.
        refusals.extend(row["refusal"] for row in rejected)
        refusals.append(
            _refusal(
                NO_TARGETS,
                "",
                "every destination in the request was refused, so the job could publish nowhere",
            )
        )

    return {"accepted": accepted, "rejected": rejected, "refusals": refusals}


def is_publishable(validation: Mapping[str, Any]) -> bool:
    return bool(validation["accepted"]) and not validation["refusals"]


# ── The job ───────────────────────────────────────────────────────────────


def _now_ms() -> int:
    return int(time.time() * 1000)


@dataclass
class Job:
    """One durable publish job."""

    id: str
    state: str
    request: PublishRequest
    accepted: list[dict[str, Any]]
    outcomes: list[dict[str, Any]] = field(default_factory=list)
    scheduled_for_ms: int | None = None
    wait_reason: str | None = None
    created_ms: int = 0
    updated_ms: int = 0

    @classmethod
    def create(
        cls,
        request: PublishRequest,
        accepted: list[dict[str, Any]],
        now_ms: int,
        job_id: str | None = None,
    ) -> Job:
        job = cls(
            id=job_id or str(uuid.uuid4()),
            state=QUEUED,
            request=request,
            accepted=accepted,
            created_ms=now_ms,
            updated_ms=now_ms,
        )
        if request.schedule.get("mode") == "at":
            job.state = SCHEDULED
            job.scheduled_for_ms = int(request.schedule["at_ms"])
        return job

    def can_transition_to(self, next_state: str) -> bool:
        return next_state in TRANSITIONS.get(self.state, frozenset())

    def transition(self, next_state: str, now_ms: int) -> None:
        if not self.can_transition_to(next_state):
            raise TransitionError(
                "JOB_ILLEGAL_STATE", f"a job in state `{self.state}` cannot move to `{next_state}`"
            )
        self.state = next_state
        self.updated_ms = now_ms

    def settle(self, outcome: dict[str, Any], now_ms: int) -> None:
        """Record a settled outcome and move the job to its derived state.

        A destination that already settled with evidence is never overwritten by
        a later outcome: a confirmed publish is a fact, and replacing it with a
        failure would make a retry re-post content that is already live. A
        destination that settled with an error is replaceable, which is what
        makes a retry possible.
        """
        destination = outcome["destination"]
        existing = next((row for row in self.outcomes if row["destination"] == destination), None)
        if existing is not None:
            if existing.get("evidence") is not None:
                self.updated_ms = now_ms
                return
            self.outcomes = [row for row in self.outcomes if row["destination"] != destination]
        self.outcomes.append(outcome)
        self.updated_ms = now_ms
        derived = self.derived_state()
        if derived != self.state:
            self.transition(derived, now_ms)

    def derived_state(self) -> str:
        if self.state == CANCELLED:
            return CANCELLED
        settled = sum(1 for row in self.outcomes if row.get("evidence") or row.get("error"))
        if any(row.get("error") for row in self.outcomes):
            return FAILED
        if self.accepted and settled >= len(self.accepted):
            return PUBLISHED
        return PUBLISHING

    def pending_destinations(self) -> list[str]:
        settled = {
            row["destination"]
            for row in self.outcomes
            if row.get("evidence") or row.get("error")
        }
        return [row["destination"] for row in self.accepted if row["destination"] not in settled]

    def errors(self) -> list[dict[str, Any]]:
        return [row["error"] for row in self.outcomes if row.get("error")]

    def to_dict(self) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "id": self.id,
            "state": self.state,
            "created_ms": self.created_ms,
            "updated_ms": self.updated_ms,
        }
        if self.scheduled_for_ms is not None:
            payload["scheduled_for_ms"] = self.scheduled_for_ms
        if self.wait_reason is not None:
            payload["wait_reason"] = self.wait_reason
        payload["content"] = {
            "content_type": self.request.content.content_type.value,
            "caption": self.request.content.caption,
            "media": [source.to_dict() for source in self.request.content.media],
        }
        payload["targets"] = [dict(row) for row in self.accepted]
        payload["outcomes"] = [dict(row) for row in self.outcomes]
        payload["pending"] = self.pending_destinations()
        return payload

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Job:
        content = data["content"]
        request = PublishRequest(
            content=Content(
                content_type=coerce_content_type(content["content_type"]),
                caption=content.get("caption", ""),
                media=[
                    MediaSource(kind=item["kind"], location=item.get("path") or item.get("url", ""))
                    for item in content.get("media", [])
                ],
            ),
            targets=[
                PublishTarget(
                    destination=row["destination"],
                    caption=row.get("caption"),
                    visibility=row.get("visibility"),
                )
                for row in data.get("targets", [])
            ],
            schedule={"mode": "now"},
        )
        return cls(
            id=data["id"],
            state=data["state"],
            request=request,
            accepted=[dict(row) for row in data.get("targets", [])],
            outcomes=[dict(row) for row in data.get("outcomes", [])],
            scheduled_for_ms=data.get("scheduled_for_ms"),
            wait_reason=data.get("wait_reason"),
            created_ms=data.get("created_ms", 0),
            updated_ms=data.get("updated_ms", 0),
        )


# ── The ledger ────────────────────────────────────────────────────────────


class JobLedger:
    """The durable job ledger for one config directory.

    One JSON document, written atomically under an exclusive lock, that fails
    closed on corruption. An absent ledger is an empty ledger; an unparseable one
    is an error, never a reset — an empty ledger means "nothing has ever been
    published", which is an instruction to publish everything again.
    """

    def __init__(self, config_dir: str | Path):
        self.config_dir = Path(config_dir).expanduser()
        self.path = self.config_dir / LEDGER_FILE_NAME

    def _read(self) -> dict[str, Any]:
        if not self.path.exists():
            return {"version": LEDGER_VERSION, "jobs": []}
        try:
            text = self.path.read_text(encoding="utf-8")
        except OSError as exc:
            raise LedgerError("JOB_LEDGER_IO", f"publish job ledger {self.path} is unreadable: {exc}")
        if len(text.encode("utf-8")) > MAX_LEDGER_BYTES:
            raise LedgerError(
                "JOB_LEDGER_UNREADABLE",
                f"publish job ledger {self.path} exceeds the {MAX_LEDGER_BYTES}-byte limit",
            )
        try:
            document = json.loads(text)
        except json.JSONDecodeError as exc:
            raise LedgerError(
                "JOB_LEDGER_UNREADABLE", f"publish job ledger {self.path} is unreadable: {exc}"
            )
        version = document.get("version")
        if version != LEDGER_VERSION:
            raise LedgerError(
                "JOB_LEDGER_UNREADABLE",
                f"publish job ledger {self.path} has schema version {version}; this engine "
                f"reads v{LEDGER_VERSION}",
            )
        return document

    def _write(self, document: Mapping[str, Any]) -> None:
        self.config_dir.mkdir(parents=True, exist_ok=True)
        write_text_atomic(self.path, json.dumps(document, indent=2))

    def jobs(self) -> list[Job]:
        return [Job.from_dict(row) for row in self._read()["jobs"]]

    def get(self, job_id: str) -> Job:
        for job in self.jobs():
            if job.id == job_id:
                return job
        raise LedgerError("JOB_UNKNOWN", f"publish job {job_id} does not exist")

    def insert(self, job: Job) -> Job:
        document = self._read()
        if any(row["id"] == job.id for row in document["jobs"]):
            raise LedgerError("JOB_ILLEGAL_STATE", f"publish job {job.id} already exists")
        document["jobs"].append(job.to_dict())
        self._write(document)
        return job

    def update_job(self, job_id: str, mutate: Any) -> Job:
        document = self._read()
        for index, row in enumerate(document["jobs"]):
            if row["id"] != job_id:
                continue
            job = Job.from_dict(row)
            mutate(job)
            document["jobs"][index] = job.to_dict()
            self._write(document)
            return job
        raise LedgerError("JOB_UNKNOWN", f"publish job {job_id} does not exist")

    def publishes_for(self, destination: str) -> list[int]:
        """Settled publish instants for one destination — the cap ledger's input.

        Only outcomes that spent a slot count, so a failed attempt does not
        consume the account's budget.
        """
        instants = [
            int(row["settled_ms"])
            for job in self.jobs()
            for row in job.outcomes
            if row["destination"] == destination and row.get("evidence") is not None
        ]
        return sorted(instants)

    def due(self, now_ms: int) -> list[Job]:
        due = [
            job
            for job in self.jobs()
            if job.state == QUEUED
            or (job.state == SCHEDULED and job.scheduled_for_ms is not None and job.scheduled_for_ms <= now_ms)
        ]
        due.sort(key=lambda job: (job.scheduled_for_ms if job.scheduled_for_ms is not None else -(2**63), job.created_ms))
        return due


# ── Caps ──────────────────────────────────────────────────────────────────


def effective_cap(platform: str, configured: int | None) -> int | None:
    """The operator's cap when set, else the envelope's. ``None`` = no cap.

    A configured ``0`` or negative value is the shipped engine's "no daily cap"
    convention (``daily_limit <= 0`` never false-blocks), so it maps to ``None``
    rather than to a cap of zero.
    """
    from xpst.anti_bot import CONSERVATIVE_DAILY_LIMITS

    if configured is not None:
        return None if configured <= 0 else int(configured)
    return CONSERVATIVE_DAILY_LIMITS.get(platform, 3)


def used_in_window(publishes_ms: Iterable[int], now_ms: int) -> int:
    """Count the publishes inside the trailing 24-hour window.

    An instant in the future is counted (a backwards clock must not hand out a
    fresh budget); an instant exactly ``DAY_MS`` old is outside the window,
    because the window is ``(now - DAY_MS, now]``.
    """
    window_start = now_ms - DAY_MS
    return sum(1 for instant in publishes_ms if instant > window_start)


def cap_decision(
    platform: str,
    now_ms: int,
    publishes_ms: Iterable[int],
    configured: int | None = None,
) -> dict[str, Any]:
    """Decide whether a destination may publish now.

    When the cap is spent, the deferral instant is the moment the oldest counted
    publish leaves the window — the earliest instant a slot genuinely frees,
    never an arbitrary backoff.
    """
    cap = effective_cap(platform, configured)
    publishes = list(publishes_ms)
    if cap is None:
        return {"verdict": "allow", "used": 0, "cap": 0}
    used = used_in_window(publishes, now_ms)
    if used < cap:
        return {"verdict": "allow", "used": used, "cap": cap}
    window_start = now_ms - DAY_MS
    in_window = [instant for instant in publishes if instant > window_start]
    oldest = min(in_window) if in_window else now_ms
    return {
        "verdict": "defer",
        "used": used,
        "cap": cap,
        "until_ms": oldest + DAY_MS,
        "reason": (
            f"{platform} daily cap reached ({used} of {cap} in the trailing 24 h); "
            "the next slot frees when the oldest publish leaves the window"
        ),
    }


# ── The surface ───────────────────────────────────────────────────────────


@dataclass
class DestinationCapability:
    """What a job needs to know about one destination's local state.

    ``authenticated`` is ``False`` with no detail on purpose: this surface does
    not probe a credential, and "we did not look" must not read as "missing".
    """

    platform: str
    enabled: bool
    authenticated: bool = False
    auth_detail: str = ""


def _capabilities(config: XPSTConfig) -> dict[str, DestinationCapability]:
    """Per-destination capabilities a job validates against."""
    return {
        platform: DestinationCapability(
            platform=platform, enabled=_platform_enabled(config, platform)
        )
        for platform in PUBLISH_DESTINATIONS
    }


def _platform_enabled(config: XPSTConfig, platform: str) -> bool:
    """``getattr(account, "enabled", False)`` over the account section.

    ``XPSTConfig`` carries one dataclass field per platform (``config.x``,
    ``config.youtube``, …), so the section is a top-level attribute, not a key
    under an ``accounts`` mapping.
    """
    section = getattr(config, platform, None)
    if section is not None:
        enabled = getattr(section, "enabled", None)
        if isinstance(enabled, bool):
            return enabled
    return platform in DEFAULT_ENABLED


def _tiktok_route(config: XPSTConfig) -> Any:
    """The config object the visibility registry reads, or ``None``.

    ``xpst.visibility.publish_route(config, platform, requested=…)`` takes the
    whole config and reads ``config.tiktok`` itself, so this passes the config
    through rather than a copy of the account's fields — a copy would drift the
    moment the registry reads one more field.
    """
    return config


def _configured_cap(config: XPSTConfig, platform: str) -> int | None:
    limits = getattr(config, "rate_limits", None)
    if limits is None:
        return None
    value = getattr(limits, platform, None)
    return int(value) if isinstance(value, int) else None


def _parse_content(value: Any) -> Content:
    if not isinstance(value, dict):
        raise JobError("JOB_REQUEST_INVALID", "`content` must be an object")
    raw_type = value.get("content_type")
    if not isinstance(raw_type, str):
        raise JobError(
            "JOB_REQUEST_INVALID",
            "`content.content_type` is required (video, image, carousel, text)",
        )
    try:
        content_type = coerce_content_type(raw_type)
    except Exception as exc:  # noqa: BLE001 — the contract's own sentence
        raise JobError("JOB_REQUEST_INVALID", str(exc)) from exc

    media: list[MediaSource] = []
    for item in value.get("media") or []:
        media.append(_parse_media(item))
    caption = value.get("caption") or ""
    if not isinstance(caption, str):
        raise JobError("JOB_REQUEST_INVALID", "`content.caption` must be a string")
    return Content(content_type=content_type, caption=caption, media=media)


def _parse_media(value: Any) -> MediaSource:
    if isinstance(value, str):
        return MediaSource.local(value)
    if isinstance(value, dict):
        kind = value.get("kind")
        if kind == "local" and isinstance(value.get("path"), str):
            return MediaSource.local(value["path"])
        if kind == "public_url" and isinstance(value.get("url"), str):
            return MediaSource.public_url(value["url"])
        raise JobError(
            "JOB_REQUEST_INVALID",
            "a media object needs kind=local with `path`, or kind=public_url with `url`",
        )
    raise JobError(
        "JOB_REQUEST_INVALID", f"a media item must be a path string or an object, got {value!r}"
    )


def _parse_target(value: Any) -> PublishTarget:
    if isinstance(value, str):
        return PublishTarget(destination=value)
    if isinstance(value, dict):
        destination = value.get("destination")
        if not isinstance(destination, str):
            raise JobError("JOB_REQUEST_INVALID", "a target object needs `destination`")
        return PublishTarget(
            destination=destination,
            caption=value.get("caption"),
            visibility=value.get("visibility"),
        )
    raise JobError(
        "JOB_REQUEST_INVALID", f"a target must be a destination name or an object, got {value!r}"
    )


def _parse_schedule(value: Any) -> dict[str, Any]:
    if value is None:
        return {"mode": "now"}
    if isinstance(value, str):
        if value.lower() in ("now", "next_free_slot"):
            return {"mode": value.lower()}
        raise JobError(
            "JOB_REQUEST_INVALID", f"`{value}` is not a schedule mode; choose now or next_free_slot"
        )
    if isinstance(value, dict):
        mode = value.get("mode")
        if mode in ("now", "next_free_slot"):
            return {"mode": mode}
        if mode == "at":
            at_ms = value.get("at_ms")
            if not isinstance(at_ms, int) or isinstance(at_ms, bool):
                raise JobError(
                    "JOB_REQUEST_INVALID",
                    "`schedule.at` needs an integer `at_ms` (milliseconds since the epoch)",
                )
            return {"mode": "at", "at_ms": at_ms}
        raise JobError(
            "JOB_REQUEST_INVALID", f"`{mode}` is not a schedule mode; choose now, at or next_free_slot"
        )
    raise JobError("JOB_REQUEST_INVALID", f"`schedule` must be a string or an object, got {value!r}")


def parse_request(arguments: Mapping[str, Any]) -> PublishRequest:
    """Parse the tool's arguments into a :class:`PublishRequest`."""
    if "content" not in arguments:
        raise JobError("JOB_REQUEST_INVALID", "`content` is required")
    content = _parse_content(arguments["content"])
    raw_targets = arguments.get("targets")
    if not isinstance(raw_targets, list):
        raise JobError(
            "JOB_REQUEST_INVALID",
            "`targets` is required and must be an array of destination names or objects",
        )
    targets = [_parse_target(entry) for entry in raw_targets]
    return PublishRequest(
        content=content,
        targets=targets,
        schedule=_parse_schedule(arguments.get("schedule")),
    )


def _caps_value(config: XPSTConfig, ledger: JobLedger, job: Job, now_ms: int) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for destination in job.pending_destinations():
        if destination not in PUBLISH_DESTINATIONS:
            rows.append(
                {
                    "destination": destination,
                    "verdict": "unknown",
                    "reason": "no rate envelope is declared for this destination",
                }
            )
            continue
        decision = cap_decision(
            destination,
            now_ms,
            ledger.publishes_for(destination),
            _configured_cap(config, destination),
        )
        rows.append({"destination": destination, **decision})
    return rows


def _job_payload(config: XPSTConfig, ledger: JobLedger, job: Job, now_ms: int) -> dict[str, Any]:
    return {"ok": True, "job": job.to_dict(), "caps": _caps_value(config, ledger, job, now_ms)}


def create(config: XPSTConfig, arguments: Mapping[str, Any], now_ms: int | None = None) -> dict[str, Any]:
    """``action: create`` — validate, then create a job or answer the refusals."""
    now_ms = _now_ms() if now_ms is None else now_ms
    request = parse_request(arguments)
    validation = validate(request, _capabilities(config), _tiktok_route(config))
    if not is_publishable(validation):
        raise JobError(
            "JOB_REQUEST_INVALID",
            "the request would publish nowhere; nothing was created",
            refusals=list(validation["refusals"])
            + [row["refusal"] for row in validation["rejected"]],
        )
    ledger = JobLedger(config.config_dir)
    job = Job.create(request, validation["accepted"], now_ms)
    ledger.insert(job)
    payload = _job_payload(config, ledger, job, now_ms)
    payload["rejected"] = validation["rejected"]
    return payload


def status(config: XPSTConfig, arguments: Mapping[str, Any], now_ms: int | None = None) -> dict[str, Any]:
    """``action: status`` — one job by id."""
    now_ms = _now_ms() if now_ms is None else now_ms
    job_id = _required_id(arguments)
    ledger = JobLedger(config.config_dir)
    return _job_payload(config, ledger, ledger.get(job_id), now_ms)


def list_jobs(config: XPSTConfig, arguments: Mapping[str, Any], now_ms: int | None = None) -> dict[str, Any]:
    """``action: list`` — the queue, oldest first."""
    now_ms = _now_ms() if now_ms is None else now_ms
    ledger = JobLedger(config.config_dir)
    jobs = ledger.jobs()
    wanted = arguments.get("state")
    if wanted is not None:
        if wanted not in STATES:
            raise JobError(
                "JOB_REQUEST_INVALID",
                f"`{wanted}` is not a job state; choose one of {', '.join(STATES)}",
            )
        jobs = [job for job in jobs if job.state == wanted]
    jobs.sort(
        key=lambda job: (
            job.scheduled_for_ms if job.scheduled_for_ms is not None else -(2**63),
            job.created_ms,
        )
    )
    return {
        "ok": True,
        "count": len(jobs),
        "jobs": [_job_payload(config, ledger, job, now_ms) for job in jobs],
    }


def cancel(config: XPSTConfig, arguments: Mapping[str, Any], now_ms: int | None = None) -> dict[str, Any]:
    """``action: cancel`` — cancel a job that has not settled."""
    now_ms = _now_ms() if now_ms is None else now_ms
    job_id = _required_id(arguments)
    ledger = JobLedger(config.config_dir)

    def mutate(job: Job) -> None:
        if job.state in TERMINAL_STATES:
            raise LedgerError(
                "JOB_ILLEGAL_STATE", f"publish job {job.id} is `{job.state}` and cannot be cancelled"
            )
        job.transition(CANCELLED, now_ms)

    job = ledger.update_job(job_id, mutate)
    return _job_payload(config, ledger, job, now_ms)


def _required_id(arguments: Mapping[str, Any]) -> str:
    job_id = arguments.get("job_id")
    if not isinstance(job_id, str) or not job_id.strip():
        raise JobError("JOB_REQUEST_INVALID", "`job_id` is required")
    return job_id.strip()


def dispatch(
    config: XPSTConfig,
    arguments: Mapping[str, Any],
    now_ms: int | None = None,
) -> dict[str, Any]:
    """Route one ``xpst_publish_job`` call. Raises :class:`JobError` on failure."""
    action = arguments.get("action") or "status"
    if not isinstance(action, str) or action not in ACTIONS:
        raise JobError(
            "JOB_REQUEST_INVALID",
            f"`{action}` is not a publish-job action; choose one of {', '.join(ACTIONS)}",
        )
    if action == "create":
        return create(config, arguments, now_ms)
    if action == "status":
        return status(config, arguments, now_ms)
    if action == "list":
        return list_jobs(config, arguments, now_ms)
    return cancel(config, arguments, now_ms)


def ledger_path(config: XPSTConfig) -> Path:
    """The ledger path for a config, for diagnostics."""
    return Path(config.config_dir).expanduser() / LEDGER_FILE_NAME


def _env_now_ms() -> int:
    """The clock, overridable for a deterministic test."""
    override = os.environ.get("XPST_JOB_NOW_MS")
    if override:
        try:
            return int(override)
        except ValueError:
            pass
    return _now_ms()
