#!/usr/bin/env python3
"""Capture the shipped Python MCP server's wire for the Rust server's parity test.

`xpst mcp start` is a stdio server: it never exits, so it cannot be a
`local_surface` row (that harness runs a command to completion and compares its
stdout). This script drives the *real* Python server over stdin/stdout — the
same protocol an agent speaks — and records what came back, so
`crates/xpst-cli/tests/mcp_stdio.rs` can hold the Rust server to the shipped
wire instead of to somebody's reading of it.

    PYTHONPATH=src XPST_PYTHON=<venv>/bin/python python xtask/scripts/capture_mcp_stdio.py

What is recorded, per scenario:

* `initialize` — the negotiated revision, the capabilities document and the
  server identity, verbatim;
* `tools/list` — the tool count, the names in order, and an FNV-1a digest of the
  parsed tool array with sorted keys. The digest is order-insensitive on
  purpose: the Python SDK re-serializes `inputSchema` in its own key order for
  the negotiated revision, so a byte comparison would pin the SDK's
  normalisation rather than the surface. The full schema content is pinned by
  `crates/xpst-mcp/tests/fixtures/python_tool_registry.json`, which the Rust
  registry embeds;
* `tools/call` — `isError` and the exact `content[0].text` body, which is the
  parity surface for a tool result (Python serves `json.dumps` output, not a
  structured field).

Scenarios differ only in the environment the server is started with, because
the consent guards are read from it:

* `default` — no `XPST_MCP_*` set: a mutating tool is refused;
* `readonly` — `XPST_MCP_READONLY=1`: a mutating tool is refused even with
  `XPST_MCP_ALLOW_MUTATIONS=1`;
* `require_confirm` — `XPST_MCP_REQUIRE_CONFIRM=1`: a mutating call without
  `"confirm": true` is refused.

Nothing here posts, uploads or mutates: every mutating call is refused by the
guard before a handler runs, and the read-only calls are local file reads.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "crates" / "xpst-cli" / "tests" / "fixtures" / "mcp_stdio.json"

# The state file every scenario starts from. It carries two recorded failures
# so `xpst_activity` answers a populated document rather than an empty one — a
# row whose expected payload is empty but whose name says "activity" is a
# fixture that passes for the wrong reason. `instagram`'s entry is a bare string
# on purpose: the handler skips a non-dict result, and `x`'s empty `error` is the
# `or "Unknown error"` fallback.
STATE = {
    "version": 2,
    "posted_videos": {
        "vid-parity": {
            "source_url": "https://example.invalid/vid-parity",
            "last_attempt": "2026-11-20T10:00:00+00:00",
            "errors": {
                "youtube": {
                    "error": "quota exceeded",
                    "retryable": True,
                    "timestamp": "2026-11-20T10:00:00+00:00",
                },
                "x": {
                    "error": "rate limited",
                    "retryable": False,
                    "timestamp": "2026-11-19T09:00:00+00:00",
                },
            },
        },
        "vid-other": {
            "source_url": "https://example.invalid/vid-other",
            "errors": {"youtube": {"error": "", "retryable": None}},
        },
    },
    "health": {"total_processed": 2, "platforms": {}},
}

# Read-only calls whose payload is byte-compared. Every one of these is ported.
# The arguments are recorded with the step so the Rust test replays the same
# call rather than guessing.
# Order matters for one row: `xpst_readiness` runs FIRST, because the Python
# server initializes its engine on the first engine-backed call (`xpst_status`)
# and that creates `credentials/`, `logs/` and `backups/`. Readiness on a
# pristine profile is the document the CLI serves; readiness after an engine
# start is a different (and machine-dependent) one.
READ_ONLY_CALLS = [
    ("xpst_readiness", {}),
    ("xpst_security_audit", {}),
    ("xpst_status", {}),
    ("xpst_config_show", {}),
    ("xpst_providers", {}),
    ("xpst_capabilities", {}),
    ("xpst_schedule_list", {}),
    ("xpst_rate_limit_status", {}),
    # `xpst_health` is the connectivity report: sources, the canonical auth
    # table, circuit breakers, state statistics, quotas and the persisted
    # cooldown view. The scenario's profile has no credentials, so every
    # provider short-circuits before a socket opens and the payload is
    # deterministic apart from the probe's own `checked_at` stamps.
    ("xpst_health", {}),
    # `xpst_auth_status` is the live authentication report: the same collector
    # the CLI uses, with the tool's own platform order, Messenger's `auto_reply`
    # and Rumble present. The scenario's profile has no credentials, so every
    # provider short-circuits before a socket opens and the payload is
    # deterministic apart from the probe's own clock stamps.
    ("xpst_auth_status", {}),
    ("xpst_best_time", {}),
    ("xpst_followers", {}),
    # `xpst_cross_post_analytics` reads the local ledger only. The three seeded
    # groups pin the three shapes: a full group (totals, rate, tier), a group
    # with a hidden like (null rate, "unknown" tier), and a group whose only
    # measured member has zero views (the per-platform rate is the INT `0`).
    ("xpst_cross_post_analytics", {}),
    # `xpst_suggest_caption` passes `video_path` as the TRANSCRIPT TEXT — the
    # handler never reads the file — so the caption is a function of the path
    # STRING. A path under the scratch profile would put the profile's own words
    # in the hashtags and make the fixture machine-dependent, so these rows use
    # a fixed media root (`XPST_MEDIA_ROOTS` in `SCENARIOS`) whose words are the
    # same on both engines. The file need not exist: the guard checks
    # containment, not existence.
    ("xpst_suggest_caption", {"video_path": "/tmp/xpst-parity-media/clip.mp4"}),
    (
        "xpst_suggest_caption",
        {"video_path": "/tmp/xpst-parity-media/a-longer-clip-name.mp4", "platform": "x"},
    ),
    # The path guard refuses a path outside every allowed root before the
    # handler runs.
    ("xpst_suggest_caption", {"video_path": "/nonexistent/parity.mp4"}),
    # No `video_path` at all: `arguments.get("video_path", "")` is falsy, so the
    # suggestions list is empty and the payload echoes `""`.
    ("xpst_suggest_caption", {}),
    ("xpst_generate_ideas", {"topic": "parity topic"}),
    ("xpst_generate_ideas", {"topic": "parity topic", "count": 3}),
    # `count` goes straight into `int()`: a numeric string is accepted, 99
    # clamps to 10, 0 clamps to 1, and a null is a TypeError the handler does
    # not catch (so the body is `Error: int() argument must be ...`).
    ("xpst_generate_ideas", {"topic": "parity topic", "count": "2"}),
    ("xpst_generate_ideas", {"topic": "parity topic", "count": 99}),
    ("xpst_generate_ideas", {"topic": "parity topic", "count": 0}),
    ("xpst_generate_ideas", {"topic": "parity topic", "count": None}),
    # A blank topic uses the default template but the payload echoes the argument.
    ("xpst_generate_ideas", {"topic": "   "}),
    # No topic: falsy, so no ideas and `count: 0`.
    ("xpst_generate_ideas", {}),
    ("xpst_activity", {}),
    ("kb_query", {"text": "parity"}),
    ("xpst_search", {"query": "parity"}),
    ("kb_areas", {}),
    ("xpst_transcript", {"video_id": "vid-parity"}),
    ("xpst_bio_get", {}),
    # `xpst_byo_app`'s read paths. The store/clear calls are in MUTATING_CALLS
    # because they write the profile, and they run after every read-only call.
    ("xpst_byo_app", {}),
    ("xpst_byo_app", {"platform": "instagram"}),
    ("xpst_byo_app", {"platform": "nope"}),
    ("xpst_byo_app", {"platform": "messenger", "app_id": "1234567890"}),
    # `xpst_chat`'s readiness half (`read` false is the default: no network).
    ("xpst_chat", {}),
    ("xpst_chat", {"platforms": ["twitch"]}),
    ("xpst_chat", {"platforms": ["nope"]}),
    # `xpst_stream`'s registry and key-presence verdict (`include_live` false).
    ("xpst_stream", {}),
    ("xpst_stream", {"platform": "youtube"}),
    ("xpst_stream", {"platform": "nope"}),
    # `xpst_preflight`'s composite: the content verdict, the post plan and the
    # route plan. Nothing is connected in this profile, so the `all` row is the
    # NO_DESTINATIONS refusal and the explicit rows are the per-destination plan.
    ("xpst_preflight", {}),
    (
        "xpst_preflight",
        {
            "media_path": "/nonexistent/parity.mp4",
            "platforms": ["youtube"],
            "caption": "parity fixture",
        },
    ),
    ("xpst_preflight", {"text": "parity text post", "platforms": ["x"]}),
    (
        "xpst_preflight",
        {"media_paths": ["/nonexistent/a.mp4", "/nonexistent/b.mp4"], "all": True},
    ),
    (
        "xpst_preflight",
        {"platforms": ["x"], "caption": "parity fixture", "overrides": {"x": "short"}},
    ),
    # A non-object override entry is the `Invalid overrides payload` document.
    ("xpst_preflight", {"platforms": ["x"], "overrides": {"x": 5}}),
    # A real media path INSIDE the profile, so the guard accepts it and the
    # handler assembles the plan and the route plan with a probed file.
    (
        "xpst_preflight",
        {
            "media_path": "<PROFILE>/clip.mp4",
            "platforms": ["youtube"],
            "caption": "parity fixture",
        },
    ),
    # `xpst_auth_start` is a static plan from the provider registry: no network,
    # no browser, no secret. `local` is a real provider with no docs URL, so the
    # payload carries `docs_url: null`; the two unknown shapes are the
    # `UNKNOWN_PROVIDER` document.
    ("xpst_auth_start", {"platform": "youtube"}),
    ("xpst_auth_start", {"platform": "local"}),
    ("xpst_auth_start", {"platform": "nope"}),
    ("xpst_auth_start", {}),
    # The setup transaction. These are read-only-classified (not in
    # `_MUTATING_TOOLS`) but they DO write `setup_transaction.json`, so they run
    # last: nothing else in the fixture reads that file. The sequence walks the
    # state machine — refusals first, while no transaction exists, then a real
    # transaction through step progress, readiness merges, deferral, errors and
    # reset.
    ("xpst_setup_status", {}),
    (
        "xpst_setup_start",
        {"selected_role_capabilities": [{"role": "source", "capability": "my_token"}]},
    ),
    ("xpst_setup_start", {"selected_role_capabilities": "source:tiktok"}),
    (
        "xpst_setup_start",
        {"selected_role_capabilities": [{"role": "nope", "capability": "tiktok"}]},
    ),
    # A non-iterable selection is a Python `TypeError` the handler does not
    # catch, so the body is `Error: 'int' object is not iterable` — not the
    # `SETUP_REQUEST_INVALID` document.
    ("xpst_setup_start", {"selected_role_capabilities": 5}),
    ("xpst_setup_start", {}),
    ("xpst_setup_status", {}),
    (
        "xpst_setup_resume",
        {"step_id": "verify_source_tiktok", "step_state": "in_progress"},
    ),
    (
        "xpst_setup_resume",
        {
            "readiness": {
                "sources": [{"capability": "tiktok", "verified": True, "live_ready": True}]
            }
        },
    ),
    # A destination that is verified but NOT live-ready: the step goes to
    # `error` and the transaction stays in progress, so the rows below exercise
    # the real state machine instead of the completed-transaction early return.
    (
        "xpst_setup_resume",
        {"readiness": {"video_destinations": {"youtube": {"verified": True, "live_ready": False}}}},
    ),
    ("xpst_setup_resume", {"readiness": {"sources": ["instagram"]}}),
    ("xpst_setup_resume", {"step_id": "nope", "step_state": "verified"}),
    ("xpst_setup_resume", {"step_id": "verify_source_tiktok"}),
    ("xpst_setup_resume", {"finish_later": True}),
    ("xpst_setup_resume", {"error": {"code": "AUTH_REQUIRED"}}),
    ("xpst_setup_resume", {"error": "token leaked"}),
    (
        "xpst_setup_resume",
        {"step_updates": {"verify_video_destination_x": {"state": "waiting_human"}}},
    ),
    # Now the destination is live-ready too, so completion is derived and the
    # transaction flips to `completed`.
    ("xpst_setup_resume", {"readiness": {"video_destinations": {"youtube": True}}}),
    # A resume on a completed transaction is the early return: the step is not
    # touched and no error is raised.
    ("xpst_setup_resume", {"step_id": "nope", "step_state": "verified"}),
    (
        "xpst_setup_reset",
        {"transaction_id": "00000000-0000-4000-8000-000000000000"},
    ),
    ("xpst_setup_reset", {}),
    ("xpst_setup_status", {}),
    (
        "xpst_setup_start",
        {
            "selected_role_capabilities": [
                {"role": "source", "capability": "youtube"},
                "video_destination:x",
            ]
        },
    ),
    ("xpst_setup_reset", {}),
]

# Calls that write the local profile, in the `default` scenario only, after
# every read-only call: a stored app changes what `xpst_providers`,
# `xpst_capabilities` and a later `xpst_byo_app` status answer, so it must not
# run before them. `xpst_byo_app` is NOT in Python's `_MUTATING_TOOLS` (it
# writes only the local encrypted store and the config mirror), so these are
# not consent-gated — the `readonly` scenario proves that by running one.
MUTATING_CALLS = [
    # A validation refusal: no store write, no config write.
    (
        "xpst_byo_app",
        {"platform": "instagram", "app_id": "12", "app_secret": "short"},
    ),
    # The store write. `instagram` and `threads` share `byo_meta_app_id`, so the
    # status after this pins the registry's store keys for both.
    (
        "xpst_byo_app",
        {"platform": "instagram", "app_id": "1234567890", "app_secret": "parity-secret-1"},
    ),
    ("xpst_byo_app", {"platform": "instagram"}),
    ("xpst_byo_app", {"platform": "threads"}),
    # And back out, so the profile the scenario leaves behind is the one it
    # started with.
    ("xpst_byo_app", {"platform": "instagram", "clear": True}),
]

# Readiness rows whose value is a property of the interpreter, not of the
# engine: the `python` row reports the Python version here and the Rust engine
# there. The row keeps its id/label/ok/severity; only the value is masked, the
# same way `local_surface.json` masks it.
MASK_CHECKS = {"xpst_readiness": ["python"]}

# Top-level payload keys whose value is the wall clock. `xpst_chat` stamps
# `checked_at` on every call, so two runs never agree on it; the key is replaced
# with a fixed marker and the rest of the document is still byte-compared.
MASK_FIELDS = {"xpst_chat": ["checked_at"]}

# Keys whose value is the wall clock, replaced at ANY depth. `xpst_health`
# stamps `checked_at`/`checked_at_iso`/`check_age_seconds` on every provider
# entry, so two runs never agree on them; the keys stay in the document (a
# dropped field still fails) and the rest is byte-compared.
MASK_KEYS_ANY_DEPTH = {
    "xpst_health": ["checked_at", "checked_at_iso", "check_age_seconds"],
    # `xpst_auth_status` stamps the same three on every provider entry and on the
    # credential watchdog's `generated_at`; the keys stay in the document (a
    # dropped field still fails) and the rest is byte-compared.
    "xpst_auth_status": [
        "checked_at",
        "checked_at_iso",
        "check_age_seconds",
        "generated_at",
        "generated_at_iso",
        # `expiry - now` on a profile whose stored token carries an expiry.
        "expires_in_seconds",
        "days_left",
    ],
}

# Keys masked at any depth for ONE scenario only (`(scenario, tool)`), because
# the same tool serves a different document on a different profile.
#
# `xpst_auth_status` on the `auth_status` scenario: the X cookie-session verdict
# is Python's twikit probe (which fails closed on a synthetic jar, and on a
# runner that can reach X answers live) where the Rust engine answers
# `unsupported` with a sentence. Pinned Rust-side by
# `a_cookie_session_is_unsupported_not_a_failed_call` in
# `crates/xpst-verify/src/identity.rs`; the keys stay in the document so a
# dropped field still fails, and the rest of every row (state, badge, bucket,
# action, session age) is still compared.
#
# `reason` is the watchdog's copy of the same sentence.
SCENARIO_MASK_KEYS_ANY_DEPTH = {
    ("auth_status", "xpst_auth_status"): [
        "error",
        "badge_reason",
        "token_state",
        "posting_error",
        "reason",
    ],
    # `xpst_auth_status` on the `auth_status_future_expiry` scenario: Python
    # refreshes the still-valid stored token first and reports the REFRESH's
    # failure, the Rust probe sends the token and reports the provider's answer.
    # Every verdict field agrees (`expired_refreshable`, the `expiring` badge,
    # the `unverifiable` bucket, `details: {}`, `probe_class: null`); only the
    # sentence differs, because it names a different failed call. Pinned
    # Rust-side by `a_future_expiry_is_sent_and_the_provider_answers` in
    # `crates/xpst-verify/src/identity.rs`.
    ("auth_status_future_expiry", "xpst_auth_status"): [
        "error",
        "badge_reason",
        "posting_error",
        "reason",
    ],
}

# Keys whose STRING value is a clock reading or a random identifier, replaced at
# any depth. The setup transaction stamps `created_at`/`updated_at` on every
# write, `started_at`/`completed_at` on every step transition and `verified_at`
# on every readiness entry, and mints a fresh v4 `transaction_id` — none of them
# is reproducible, and all of them are the document's own bookkeeping rather
# than its verdict. A `null` is left alone so "never stamped" is still compared.
MASK_KEYS = {
    "xpst_setup_start": ["transaction_id", "created_at", "updated_at", "started_at", "completed_at", "verified_at"],
    "xpst_setup_status": ["transaction_id", "created_at", "updated_at", "started_at", "completed_at", "verified_at"],
    "xpst_setup_resume": ["transaction_id", "created_at", "updated_at", "started_at", "completed_at", "verified_at"],
    "xpst_setup_reset": ["transaction_id", "created_at", "updated_at", "started_at", "completed_at", "verified_at"],
    # A schedule entry mints a fresh v4 id and stamps `created_at` on every add,
    # so those four keys are the entry's bookkeeping rather than its verdict.
    # `scheduled_time` and `scheduled_time_local` are NOT masked: the scenario
    # pins `TZ`, so they are a property of the engine.
    "xpst_schedule_add": ["id", "operation_id", "idempotency_key", "created_at"],
    # `paused_at` is the marker's own clock reading, reported by the listing.
    "xpst_schedule_list": ["id", "operation_id", "idempotency_key", "created_at", "paused_at"],
    # `pause()` stamps `datetime.now(timezone.utc)`; the reason is compared.
    "xpst_schedule_pause": ["paused_at"],
    # `generated_at` is the report's own clock reading and `staleness_hours` is
    # measured from it; `last_captured` and `staleness` are fixture values and
    # stay compared.
    "xpst_analytics": ["generated_at", "staleness_hours"],
}

# Helper scripts the readiness and security checks probe. Pinned so the
# `ffmpeg_available` / helper rows are the fixture's, not the machine's.
# The Python server initializes its engine at startup, which creates
# `credentials/` and `backups/` before the first tool call. Seeding them makes
# the readiness `directories` row the same document on both engines instead of
# a property of the Python server's startup order.
SEED_DIRS = ["credentials", "backups"]

# `bin/ffmpeg` answers BOTH questions the fixture asks of it: `readiness` reads the
# version banner off stdout, and `xpst_preflight`'s loudness pass reads the
# `loudnorm` JSON block off stderr. A real ffmpeg does both; a stub that only
# printed the banner would make the loudness verdict a parse failure.
HELPER_SCRIPTS = {
    "bin/ffmpeg": (
        "#!/bin/sh\n"
        'echo "ffmpeg version 9.9.9-test Copyright (c) the xPST parity fixture"\n'
        "cat >&2 <<'JSON'\n"
        "[Parsed_loudnorm_0 @ 0x1]\n"
        "{\n"
        '\t"input_i" : "-13.50",\n'
        '\t"input_tp" : "-1.20",\n'
        '\t"input_lra" : "3.10",\n'
        '\t"input_thresh" : "-24.00",\n'
        '\t"output_i" : "-14.00"\n'
        "}\n"
        "JSON\n"
        "exit 0\n"
    ),
    "bin/yt-dlp": "#!/bin/sh\necho \"2026.01.01\"\n",
    # `xpst_preflight` probes media through ffprobe. A stand-in that prints a
    # fixed probe document makes every media row a property of the fixture
    # instead of the host's codecs (h264/yuv420p 1080x1920, 12.5 s, 2 Mbps, AAC).
    "bin/ffprobe": (
        "#!/bin/sh\n"
        "cat <<'JSON'\n"
        '{"streams":[{"codec_type":"video","codec_name":"h264","pix_fmt":"yuv420p",'
        '"width":1080,"height":1920,"avg_frame_rate":"30/1","r_frame_rate":"30/1",'
        '"bit_rate":"2000000","disposition":{"attached_pic":0}},'
        '{"codec_type":"audio","codec_name":"aac","sample_rate":"44100"}],'
        '"format":{"duration":"12.5","bit_rate":"2100000",'
        '"format_name":"mov,mp4,m4a,3gp,3g2,mj2"}}\n'
        "JSON\n"
    ),
}

# Plain files the fixture seeds beside the profile. `clip.mp4` is not a real
# video: ffprobe is the stub above, so its bytes only have to exist.
SEED_FILES = {"clip.mp4": "x" * 64}

#: The `batch` scenario's profile: one connected destination (YouTube, no
#: credential) and no source configured, so a run answers the shipped "not
#: configured" sentence without dialling. The download directory is inside the
#: profile so the retry's glob is a property of the fixture.
BATCH_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: <PROFILE>/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n"
)

#: Three records: a YouTube failure with a local file, an X-only failure, and a
#: YouTube failure with no media file.
BATCH_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "tiktok:111": {
                "caption": "one",
                "posted_to": {},
                "errors": {"youtube": {"error": "boom"}},
            },
            "tiktok:222": {
                "caption": "two",
                "posted_to": {},
                "errors": {"x": {"error": "boom"}},
            },
            "tiktok:333": {
                "caption": "three",
                "posted_to": {},
                "errors": {"youtube": {"error": "boom"}},
            },
        },
        "health": {"total_processed": 3, "platforms": {}},
    },
    indent=2,
)

#: A stand-in ffprobe: the retry's media probe must be a property of the fixture,
#: not of the runner's ffprobe build.
BATCH_FFPROBE_STUB = (
    "#!/bin/sh\n"
    "cat <<'JSON'\n"
    '{"streams":[{"codec_type":"video","codec_name":"h264","pix_fmt":"yuv420p",'
    '"width":1080,"height":1920,"avg_frame_rate":"30/1","r_frame_rate":"30/1",'
    '"bit_rate":"2000000","disposition":{"attached_pic":0}},'
    '{"codec_type":"audio","codec_name":"aac","sample_rate":"44100"}],'
    '"format":{"duration":"12.5","bit_rate":"2100000",'
    '"format_name":"mov,mp4,m4a,3gp,3g2,mj2"}}\n'
    "JSON\n"
)

#: A scripted `yt-dlp` for the `batch_run` scenario: `--dump-json` lists one
#: entry, a download writes the file `-o` names. The source half is a child
#: process in both engines, so this is what makes `xpst_run` reach the publish
#: path with no network at all.
BATCH_YTDLP_STUB = (
    "#!/bin/sh\n"
    'for arg in "$@"; do\n'
    '  if [ "$arg" = "--dump-json" ]; then LIST=1; fi\n'
    "done\n"
    'if [ -n "$LIST" ]; then\n'
    "  echo '{\"id\":\"111\",\"description\":\"first clip\",\"duration\":12.5,"
    "\"uploader\":\"someone\",\"url\":\"https://www.tiktok.com/@someone/video/111\"}'\n"
    "  exit 0\n"
    "fi\n"
    'prev=""\n'
    'for arg in "$@"; do\n'
    '  if [ "$prev" = "-o" ]; then OUT="$arg"; fi\n'
    '  prev="$arg"\n'
    "done\n"
    'if [ -n "$OUT" ]; then\n'
    "  i=0\n"
    '  while [ $i -lt 2048 ]; do printf x; i=$((i+1)); done > "$OUT"\n'
    "  exit 0\n"
    "fi\n"
    "exit 0\n"
)

#: The `batch_run` scenario's profile: one connected destination (YouTube, no
#: credential) and a scripted TikTok source, so `xpst_run` fetches, downloads and
#: attempts the upload — the document the shipped handler serves for a real run.
BATCH_RUN_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: <PROFILE>/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n    username: someone\n"
)

#: The `batch_run` scenario's seeded state: one record per source, each missing
#: YouTube, each with its file in `downloads/`. The `xpst_backfill` calls filter
#: on `source`, so each must attempt exactly one of them.
BATCH_RUN_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "ttclip": {
                "source_url": "",
                "source_platform": "tiktok",
                "caption": "tt",
                "posted_to": {},
                "downloaded_at": "2026-12-01T00:00:00.000000",
                "last_attempt": "2026-12-01T00:00:00.000000",
                "content_hash": None,
            },
            "ytclip": {
                "source_url": "",
                "source_platform": "youtube",
                "caption": "yt",
                "posted_to": {},
                "downloaded_at": "2026-12-01T00:00:00.000000",
                "last_attempt": "2026-12-01T00:00:00.000000",
                "content_hash": None,
            },
        },
        "health": {
            "total_processed": 2,
            "last_check": None,
            "last_wake_check": None,
            "platforms": {},
            "sources": {},
        },
    },
    indent=2,
)

#: `xpst_run`'s calls on that profile: the live run (which downloads and
#: attempts), then the dry run that must see the record the live run wrote under
#: the RAW source id and select nothing.
BATCH_RUN_CALLS = [
    # The live cycle the rest of this scenario is about. The server runs with
    # `XPST_ALLOW_LIVE_PUBLISH=1` (the scenario's env), because the guard is a
    # per-process switch and the MCP server is one process — the refusal itself
    # is pinned by the CLI rows and by `crates/xpst-cli/tests/live_guard.rs`.
    ("xpst_run", {}),
    ("xpst_run", {"dry_run": True}),
    # `xpst_backfill`'s `source` filter: the live run above wrote a record whose
    # `source_platform` is `tiktok`, so a `youtube` filter must select NOTHING
    # (the shipped `engine.backfill` filters before the limit). Ignoring the
    # argument attempted the tiktok record — the defect this call exists for.
    ("xpst_backfill", {"source": "youtube", "max_count": 10}),
    # …and the same tool with the matching source, which DOES attempt it.
    ("xpst_backfill", {"source": "tiktok", "max_count": 10}),
]

#: The `batch_run_outside_the_window` scenario's calls: the same three batch
#: tools, on a profile whose clock is pinned OUTSIDE the posting window and whose
#: `TZ` is a real zone. The shipped engine answers the anti-bot gate as a FAILED
#: row (`Outside posting hours (8am-11pm), deferred`, `metadata.resume_after` a
#: LOCAL instant) and queues nothing; the batch verdict reads the row as a
#: non-attempt, so `xpst_run`/`xpst_backfill` report `exit_code: 0` and the retry
#: reports `RETRY_FAILED` carrying the gate's own sentence.
#: The `batch_run_outside_the_window` scenario's state: the shared batch records
#: plus one that carries a RECORDED failure on YouTube and a file beside it, so
#: `xpst_failures_retry` resolves a target and the anti-bot gate is what answers.
BATCH_RUN_OUTSIDE_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "ttclip": {
                "source_url": "",
                "source_platform": "tiktok",
                "caption": "tt",
                "posted_to": {},
                "downloaded_at": "2026-12-01T00:00:00.000000",
                "last_attempt": "2026-12-01T00:00:00.000000",
                "content_hash": None,
            },
            "ttfail": {
                "source_url": "",
                "source_platform": "tiktok",
                "caption": "failed once",
                "posted_to": {},
                "downloaded_at": "2026-12-01T00:00:00.000000",
                "last_attempt": "2026-12-01T00:00:00.000000",
                "content_hash": None,
                "errors": {"youtube": {"error": "boom"}},
            },
        },
        "health": {
            "total_processed": 2,
            "last_check": None,
            "last_wake_check": None,
            "platforms": {},
            "sources": {},
        },
    },
    indent=2,
)

BATCH_RUN_OUTSIDE_CALLS = [
    ("xpst_run", {}),
    ("xpst_backfill", {"platforms": ["youtube"], "source": "tiktok"}),
    # The retry's target is a record the SHIPPED engine's own `xpst_run` wrote
    # (the first call above), so the id is the raw source id and the file is the
    # one the source downloaded — not a seeded record the run would have to
    # invent. `tiktok:111` is not a key in this profile's state.
    ("xpst_failures_retry", {"video_id": "111", "platform": "youtube"}),
    # …and the same target with a file beside it, so the plan resolves and the
    # gate is the thing that answers: `attempted: true`, `posted: false`,
    # `RETRY_FAILED` carrying the gate's own sentence.
    ("xpst_failures_retry", {"video_id": "ttfail", "platform": "youtube"}),
]

#: The `batch_run_bluesky_only` scenario's config: Bluesky is the ONLY enabled
#: destination, and it cannot publish video. The shipped `_handle_run` refuses
#: only when NO uploader initialised (`_engine_uploaders(engine)` empty), so a
#: Bluesky-only profile RUNS the cycle, fetches, and reports the content
#: refusal per destination — `exit_code: 0`, `batch_status: nothing_to_do`.
#: The Rust tool refused with `NO_ROUTE_FOR_FORMAT` instead, a document for a
#: run the shipped handler performs.
BATCH_BLUESKY_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: <PROFILE>/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: false\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n    username: someone\n"
    "  bluesky:\n    enabled: true\n"
)

#: The `batch_run_bluesky_only` scenario's calls: the live run (which fetches,
#: downloads and reports the refusal), then `xpst_backfill` on the record that
#: run wrote — the same content refusal, as a batch row.
BATCH_BLUESKY_CALLS = [
    ("xpst_run", {}),
    ("xpst_backfill", {"platforms": ["bluesky"], "source": "tiktok"}),
]

#: The `batch_run_no_destinations` scenario's config: nothing enabled at all, so
#: `_engine_uploaders(engine)` is empty and the shipped `_handle_run` answers
#: `_no_destinations_result` — `json.dumps(..., indent=2)` with `isError=True`.
#: The Rust tool served the same payload through the registry's `Compact`
#: renderer as a SUCCESS result, which is a different wire document.
BATCH_NOTHING_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: <PROFILE>/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: false\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n    username: someone\n"
)

BATCH_NOTHING_CALLS = [("xpst_run", {})]

#: The `batch_run_partial` scenario's state: one record already posted to
#: YouTube and still missing X, with its file present. The run attempts X only
#: (no cookie jar, so it fails) and reports YouTube `published` — a PARTIAL
#: result. `CrossPostResult.partial_success` is `any(is_published)`, so the
#: shipped `_serialize_result` serves `partial_success: true`; deriving the flag
#: from the run's status word reported `false`.
BATCH_PARTIAL_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            # Keyed on the RAW source id the scripted `yt-dlp` lists (`111`), so
            # the shipped `_process_video`'s `state.is_video_posted` settles
            # YouTube as an `already_posted` no-op and only X is attempted.
            "111": {
                "source_url": "",
                "source_platform": "tiktok",
                "caption": "tt",
                "posted_to": {"youtube": {"id": "yt-1", "url": "https://youtu.be/yt-1"}},
                "downloaded_at": "2026-12-01T00:00:00.000000",
                "last_attempt": "2026-12-01T00:00:00.000000",
                "content_hash": None,
            }
        },
        "health": {
            "total_processed": 1,
            "last_check": None,
            "last_wake_check": None,
            "platforms": {},
            "sources": {},
        },
    },
    indent=2,
)

BATCH_PARTIAL_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: <PROFILE>/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: true\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n    username: someone\n"
)

BATCH_PARTIAL_CALLS = [("xpst_run", {})]

#: The `batch_run_video_and_text` scenario's config: a VIDEO destination
#: (YouTube) beside a TEXT-ONLY one (Bluesky). The shipped `check_and_post`
#: iterates `engine._platforms` — every initialised uploader — and
#: `_process_video` has no `_content_refusal`, so Bluesky is an ATTEMPT that
#: fails in the encoder (`Encoding failed: Unknown platform: bluesky`). The Rust
#: `xpst_run` served the video route as its destination set, so Bluesky was
#: missing from the wire document entirely.
BATCH_VIDEO_AND_TEXT_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: <PROFILE>/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n    username: someone\n"
    "  bluesky:\n    enabled: true\n"
)

BATCH_VIDEO_AND_TEXT_CALLS = [("xpst_run", {})]

# The knowledge workspace the KB tools read. `_xpst_home()` is `XPST_HOME`, else
# `~/.xpst`, and `HOME` is the scratch profile — so the workspace is
# `<profile>/.xpst/knowledge/default`. Seeding it here is what makes `kb_areas`
# and `xpst_transcript` answer a populated document instead of an empty one.
KNOWLEDGE_AREAS = {
    "area-basics": {
        "id": "area-basics",
        "label": "Basics",
        "centroid": [],
        "nugget_ids": ["nug-1", "nug-2"],
        "order_index": 0,
    },
    "area-advanced": {
        "id": "area-advanced",
        "label": "Advanced",
        "centroid": [],
        "nugget_ids": ["nug-3"],
        "order_index": 1,
    },
}

TRANSCRIPTS = {
    "vid-parity": {
        "content_hash": "vid-parity",
        "text": "parity transcript body",
        "segments": [
            {"start": 0.0, "end": 1.5, "text": "parity"},
            {"start": 1.5, "end": 3.0, "text": "fixture"},
        ],
    }
}

# Follower snapshots, written through the shipped `AnalyticsStore` so the schema
# and the timestamp normalisation are the engine's, not this script's.
FOLLOWER_SNAPSHOTS = [
    ("youtube", 1200, "2026-11-01T00:00:00+00:00"),
    ("youtube", 1240, "2026-11-08T00:00:00+00:00"),
    ("youtube", 1310, "2026-11-15T00:00:00+00:00"),
    ("x", 480, "2026-11-15T00:00:00+00:00"),
    ("instagram", 900, "2026-11-01T00:00:00+00:00"),
    ("instagram", 875, "2026-11-15T00:00:00+00:00"),
]

POST_ARGUMENTS = {
    "media_path": "/nonexistent/parity.mp4",
    "platforms": ["youtube"],
    "caption": "parity fixture",
}

#: The `post_dry_run` scenario's calls, in order: a text post, a media post with
#: a real file, and a request with nothing to post. The LIVE half is deliberately
#: absent — the shipped handler would attempt a real upload, and the Rust engine
#: answers a typed `not_implemented` there, so it is pinned Rust-side by a unit
#: test rather than captured.
# The batch tools (tranche 7): `xpst_run`, `xpst_backfill` and
# `xpst_failures_retry`. All three are consent-gated (they post), so the
# scenario allows mutations; every call here is a REFUSAL or a dry run, so
# nothing reaches a provider.
#
# The profile has one connected destination (YouTube, no credential) and no
# source configured, which is what makes the payloads deterministic: the source
# answers the shipped "not configured" sentence without dialling, and the
# retry's upload fails on the credential rather than on the network.
BATCH_CALLS = [
    # No destination connected: the route resolver's own error, before the
    # source is asked.
    ("xpst_run", {}),
    # A dry run on a profile whose source is unconfigured: nothing fetched.
    ("xpst_run", {"dry_run": True}),
    # `catch_up` widens the fetch window; the payload records the count.
    ("xpst_run", {"dry_run": True, "catch_up": True}),
    # `xpst_backfill`'s dry run reports the plan, not a post.
    ("xpst_backfill", {"dry_run": True}),
    ("xpst_backfill", {"dry_run": True, "platforms": ["youtube", "x"], "max_count": 3}),
    # Failure-target resolution over MCP: the four refusals.
    ("xpst_failures_retry", {"video_id": "tiktok:999", "platform": "youtube"}),
    ("xpst_failures_retry", {"video_id": "tiktok:222", "platform": "youtube"}),
    ("xpst_failures_retry", {"video_id": "tiktok:333", "platform": "youtube"}),
    # The plan resolves and the upload is attempted: the destination has no
    # credential, so the tool reports the uploader's own sentence with
    # `attempted: true` and `posted: false`.
    ("xpst_failures_retry", {"video_id": "tiktok:111", "platform": "youtube"}),
]

POST_DRY_RUN_CALLS = [
    {"dry_run": True, "text": "hello world"},
    {
        "dry_run": True,
        "video_path": "<PROFILE>/clip.mp4",
        "caption": "hello clip",
        "platforms": ["x"],
    },
    {"dry_run": True, "caption": "nothing to post"},
]

# Cross-post groups, written through the shipped `AnalyticsStore` so the schema
# and the `platforms_json` encoding are the engine's. `created_at` is explicit
# because `record_cross_post_group()` stamps `now`, and the read is
# `ORDER BY created_at DESC` — a fixture whose order moved on every capture
# would pin the clock, not the engine.
#
# Three groups, one per shape the report can take:
#
# * `hash-parity-a` — every metric reported by both members, so the group rate
#   is real: (90 + 30 + 15) / 3000 * 100 = 4.5 → "medium".
# * `hash-parity-b` — a hidden like on the YouTube member, so the group rate is
#   `null` and the tier "unknown" rather than a rate computed from a
#   fabricated zero.
# * `hash-parity-c` — the only measured member has zero views, so its
#   per-platform rate is the INT `0` (Python's `else 0`), while the second
#   member has no snapshots at all, which keeps the group rate `null` instead
#   of dividing by zero.
CROSS_POST_GROUPS = [
    (
        "hash-parity-a",
        "vid-parity",
        "parity caption",
        "https://example.invalid/vid-parity",
        "2026-11-20T10:00:00+00:00",
        [
            {"platform": "youtube", "post_id": "yt-1", "url": "https://example.invalid/yt-1"},
            {"platform": "x", "post_id": "x-1", "url": "https://example.invalid/x-1"},
        ],
    ),
    (
        "hash-parity-b",
        "vid-other",
        None,
        None,
        "2026-11-19T10:00:00+00:00",
        [
            {"platform": "youtube", "post_id": "yt-2", "url": "https://example.invalid/yt-2"},
            {"platform": "instagram", "post_id": "ig-2", "url": "https://example.invalid/ig-2"},
        ],
    ),
    (
        "hash-parity-c",
        "vid-zero",
        "zero views",
        "https://example.invalid/vid-zero",
        "2026-11-18T10:00:00+00:00",
        [
            {"platform": "x", "post_id": "x-3", "url": "https://example.invalid/x-3"},
            {"platform": "threads", "post_id": "th-4", "url": "https://example.invalid/th-4"},
        ],
    ),
]

# `(platform, post_id, captured_at, views, likes, comments, shares)`. `yt-1`
# carries two snapshots so "the LAST one wins" is pinned rather than assumed.
METRIC_SNAPSHOTS = [
    ("youtube", "yt-1", "2026-11-10T00:00:00+00:00", 900, 40, 8, 4),
    ("youtube", "yt-1", "2026-11-20T00:00:00+00:00", 1000, 50, 10, 5),
    ("x", "x-1", "2026-11-20T00:00:00+00:00", 2000, 40, 20, 10),
    # A hidden like: `likes` stays NULL, which is "not reported", not zero.
    ("youtube", "yt-2", "2026-11-19T00:00:00+00:00", 500, None, 5, 2),
    ("instagram", "ig-2", "2026-11-19T00:00:00+00:00", 800, 20, 4, 1),
    # Zero views with every metric reported: the per-platform rate is `0`.
    ("x", "x-3", "2026-11-18T00:00:00+00:00", 0, 0, 0, 0),
]

# The queue the `mutations` scenario starts from: one pending text entry with a
# fixed id, an explicit zone and an explicit instant, so `xpst_schedule_cancel`
# has a real target and `xpst_schedule_list` has a row whose rendering is a
# property of the fixture rather than of the host's clock.
SEEDED_SCHEDULE = json.dumps(
    [
        {
            "id": "seed-parity-1",
            "operation_id": "seed-operation-1",
            "idempotency_key": "seed-operation-1",
            "video_path": "",
            "caption": "seeded parity entry",
            "per_platform_captions": {},
            "platforms": ["x"],
            "scheduled_time": "2026-12-05T15:00:00+00:00",
            "timezone": "America/Denver",
            "status": "pending",
            "created_at": "2026-11-01T00:00:00",
            "completed_at": None,
            "error": None,
            "post_results": {},
            "repeat_rule": None,
            "content_type": "text",
        }
    ],
    indent=2,
    ensure_ascii=False,
)

# The schedule writers, in the `mutations` scenario only. Every one of these is
# a local JSON write under the scratch profile — no network, no provider, no
# posting. The order matters: the pause pair brackets a listing, the adds run
# before the cancels, and the final listing shows what survived.
SCHEDULE_WRITE_CALLS = [
    # The queue as seeded: one pending entry, not paused.
    ("xpst_schedule_list", {}),
    # Pause: the first call creates the marker, the second reports it existed.
    ("xpst_schedule_pause", {"reason": "parity pause"}),
    ("xpst_schedule_pause", {}),
    ("xpst_schedule_list", {}),
    ("xpst_schedule_resume", {}),
    ("xpst_schedule_resume", {}),
    # A text post: no `video_path`, so `content_type=text` and the caption IS
    # the post. The naive time is read in the pinned zone.
    (
        "xpst_schedule_add",
        {"caption": "parity text", "scheduled_time": "2026-12-01T09:30:00"},
    ),
    # A video post with an explicit offset, an explicit platform and a repeat
    # rule. `content_type` is absent from the entry: the handler passes `None`
    # for a video, and `ScheduleManager.add` only writes the key when it is set.
    (
        "xpst_schedule_add",
        {
            "video_path": "<PROFILE>/clip.mp4",
            "caption": "parity video",
            "scheduled_time": "2026-12-02T09:30:00+00:00",
            "platforms": ["youtube"],
            "repeat_rule": "weekly",
        },
    ),
    # A trailing separator is normalised away by `str(Path(...))`.
    (
        "xpst_schedule_add",
        {
            "video_path": "<PROFILE>/clip.mp4/",
            "caption": "parity slash",
            "scheduled_time": "2026-12-03T09:30:00",
        },
    ),
    # Two overrides: the entry keeps the caller's key order, not a sorted one.
    (
        "xpst_schedule_add",
        {
            "caption": "parity overrides",
            "scheduled_time": "2026-12-04T09:30:00",
            "overrides": {"x": "short", "youtube": {"text": "long"}},
        },
    ),
    # ── refusals ────────────────────────────────────────────────────────────
    # `fromisoformat`'s own sentence, inside the handler's `Bad scheduled_time`.
    ("xpst_schedule_add", {"caption": "c", "scheduled_time": "not-a-time"}),
    # A path inside the profile passes the argument guard and then fails the
    # handler's own existence check.
    (
        "xpst_schedule_add",
        {
            "caption": "c",
            "scheduled_time": "2026-12-01T09:30:00",
            "video_path": "<PROFILE>/nope.mp4",
        },
    ),
    # A non-object override entry is the `Invalid overrides payload` document.
    (
        "xpst_schedule_add",
        {"caption": "c", "scheduled_time": "2026-12-01T09:30:00", "overrides": {"x": 5}},
    ),
    # An unknown destination and an empty list are two different errors.
    (
        "xpst_schedule_add",
        {"caption": "c", "scheduled_time": "2026-12-01T09:30:00", "platforms": ["nope"]},
    ),
    (
        "xpst_schedule_add",
        {"caption": "c", "scheduled_time": "2026-12-01T09:30:00", "platforms": []},
    ),
    # A STRING platform list is iterated character by character by Python's
    # `normalize_platforms`, so `"youtube"` becomes six one-letter destinations.
    (
        "xpst_schedule_add",
        {"caption": "c", "scheduled_time": "2026-12-01T09:30:00", "platforms": "youtube"},
    ),
    (
        "xpst_schedule_add",
        {"caption": "c", "scheduled_time": "2026-12-01T09:30:00", "repeat_rule": "hourly"},
    ),
    # `arguments["caption"]` and `arguments["scheduled_time"]` are hard indexes.
    ("xpst_schedule_add", {"scheduled_time": "2026-12-01T09:30:00"}),
    ("xpst_schedule_add", {"caption": "c"}),
    # A non-string caption dies on `len()` inside the plan, a non-string time on
    # `fromisoformat`, and a non-string path on `Path(...)`.
    ("xpst_schedule_add", {"caption": 5, "scheduled_time": "2026-12-01T09:30:00"}),
    ("xpst_schedule_add", {"caption": "c", "scheduled_time": 5}),
    (
        "xpst_schedule_add",
        {"caption": "c", "scheduled_time": "2026-12-01T09:30:00", "video_path": 5},
    ),
    # ── cancel ──────────────────────────────────────────────────────────────
    ("xpst_schedule_cancel", {"entry_id": "nope"}),
    ("xpst_schedule_cancel", {"entry_id": "nope", "dry_run": True}),
    ("xpst_schedule_cancel", {"entry_id": "seed-parity-1", "dry_run": True}),
    ("xpst_schedule_cancel", {"entry_id": "seed-parity-1"}),
    # The same id again: the entry is gone, so this is POST_NOT_FOUND.
    ("xpst_schedule_cancel", {"entry_id": "seed-parity-1"}),
    ("xpst_schedule_cancel", {}),
    # The queue after the writes: the added entries, no seeded one.
    ("xpst_schedule_list", {}),
    # ── the SSRF case the URL guard exists for ──────────────────────────────
    # The URL half of `_argument_shape_block` only ever sees a URL on the three
    # tools whose schema DECLARES one — `xpst_run`, `xpst_backfill` and
    # `kb_add`, all `source`. (An undeclared argument never reaches the guard:
    # the Python SDK rejects it against `additionalProperties: false` first,
    # with `Input validation error: Additional properties are not allowed`.)
    #
    # Only the BLOCKED rows are captured. An allowed `source` would make the
    # Python handler really fetch it — `kb_add` through yt-dlp, `xpst_run`
    # through the source service — and the capture must not touch the network.
    # The allowed half is pinned by `an_allowed_url_reaches_the_handler` in
    # `crates/xpst-cli/tests/mcp_stdio.rs`, which drives the Rust server only.
    #
    # Every URL here is a LITERAL address or a name-blocklisted host, so neither
    # engine resolves anything.
    ("kb_add", {"source": "http://127.0.0.1:8080/x"}),
    ("kb_add", {"source": "http://169.254.169.254/latest/meta-data/"}),
    ("kb_add", {"source": "http://[::ffff:127.0.0.1]/x"}),
    # A reserved address rather than a CGNAT one: the fixture is JSON, which cannot
    # carry the `public-safety: allow-private-ip` pragma, and CGNAT is already
    # pinned by the 235-row net_guard capture.
    ("kb_add", {"source": "http://240.0.0.1/x"}),
    ("kb_add", {"source": "http://localhost/x"}),
    ("kb_add", {"source": "http://user:pass@1.1.1.1/x"}),
    ("kb_add", {"source": "ftp://1.1.1.1/x"}),
    ("kb_add", {"source": "http://1.1.1.1:99999/x"}),
    # `xpst_backfill` takes the same `source` with no enum, so the guard is
    # per-argument rather than special-cased to `kb_add`. (`xpst_run` also
    # declares `source`, but its schema pins an `enum` of platform names, so the
    # SDK rejects a URL there before the guard ever sees it — which is why
    # `_URL_ARG_NAMES` includes `source` at all.)
    ("xpst_backfill", {"source": "http://169.254.169.254/latest/meta-data/"}),
]

# The `analytics` scenario's state: publish records that exercise every outcome
# branch the report has. `youtube` ids are recorded but ownership cannot be
# verified (the check is a network call), so they are dropped; `x` carries a
# published post, a deleted one, a legacy `post_id` with no metrics, a post whose
# snapshot came from a FAILED collection, one with no id at all (a failed
# upload) and one whose id is not in the ownership set (a foreign post).
ANALYTICS_STATE = {
    "version": 2,
    "posted_videos": {
        "vid-alpha": {
            "source_url": "https://example.invalid/vid-alpha",
            "downloaded_at": "2026-11-10T00:00:00+00:00",
            "posted_to": {
                "youtube": {
                    "id": "yt-1",
                    "url": "https://example.invalid/yt-1",
                    "timestamp": "2026-11-10T01:00:00+00:00",
                },
                "x": {
                    "id": "x-1",
                    "url": "https://example.invalid/x-1",
                    "timestamp": "2026-11-10T01:00:00+00:00",
                },
            },
        },
        "vid-beta": {
            "downloaded_at": "2026-11-11T00:00:00+00:00",
            "posted_to": {
                "youtube": {
                    "id": "yt-2",
                    "soft_hidden": True,
                    "timestamp": "2026-11-11T01:00:00+00:00",
                },
                "instagram": {
                    "id": "ig-2",
                    "url": "https://example.invalid/ig-2",
                    "timestamp": "2026-11-11T01:00:00+00:00",
                },
            },
        },
        "vid-gamma": {
            "posted_to": {
                "x": {"id": "x-3", "deleted": True, "timestamp": "2026-11-12T01:00:00+00:00"},
            },
        },
        # The legacy `post_id` key, and an error that does NOT make it failed
        # (the id resolved, so the publish is recorded).
        "vid-delta": {
            "posted_to": {
                "x": {"post_id": "x-4", "timestamp": "2026-11-13T01:00:00+00:00"},
            },
            "errors": {"x": {"error": "rate limited", "retryable": True}},
        },
        "vid-epsilon": {
            "posted_to": {
                "threads": {"id": "th-5", "timestamp": "2026-11-14T01:00:00+00:00"},
            },
        },
        "vid-zeta": {
            "posted_to": {
                "x": {
                    "id": "x-6",
                    "url": "https://example.invalid/x-6",
                    "timestamp": "2026-11-15T01:00:00+00:00",
                },
            },
        },
        # No platform id and an error: the publish FAILED, so the outcome is
        # `failed` and the id-less record is dropped as unowned.
        "vid-eta": {
            "posted_to": {"x": {"timestamp": "2026-11-16T01:00:00+00:00"}},
            "errors": {"x": {"error": "upload failed", "retryable": False}},
        },
        # An id that is not in the verified ownership set: a foreign post.
        "vid-theta": {
            "posted_to": {
                "x": {"id": "x-foreign", "timestamp": "2026-11-17T01:00:00+00:00"},
            },
        },
    },
}

# `(platform, post_id, captured_at, views, likes, comments, shares,
# collection_status, extra_json)`. `x-6` was recorded during a FAILED
# collection, so its numbers stay visible but out of the totals; `th-5` has a
# row with every metric NULL, which is "not reported" rather than zero.
ANALYTICS_SNAPSHOTS = [
    ("youtube", "yt-1", "2026-11-20T00:00:00+00:00", 1000, 50, 10, 5, None, None),
    (
        "x",
        "x-1",
        "2026-11-20T00:00:00+00:00",
        2000,
        40,
        20,
        10,
        "ok",
        # X's `quotes`/`bookmarks` are capability metrics but not canonical
        # families, so they survive in the raw `posts` row and never reach
        # `metrics`.
        '{"quotes": 3, "bookmarks": 7}',
    ),
    ("instagram", "ig-2", "2026-11-19T00:00:00+00:00", 800, 20, 4, 1, None, None),
    ("x", "x-3", "2026-11-18T00:00:00+00:00", 0, 0, 0, 0, "ok", None),
    ("x", "x-6", "2026-11-17T00:00:00+00:00", 999, 9, 9, 9, "failed", None),
    ("threads", "th-5", "2026-11-16T00:00:00+00:00", None, None, None, None, None, None),
]

# `(platform, captured_at, status, error, reason, detail, attempted, failures,
# requested, collected)`. `youtube`'s last attempt FAILED, so its recorded
# numbers (none, because ownership is unverified) are labelled untrusted;
# `instagram`, `tiktok` and `threads` have no run at all and report `unknown`.
ANALYTICS_COLLECTION_RUNS = [
    (
        "youtube",
        "2026-11-21T00:00:00+00:00",
        "failed",
        "quota exceeded",
        "quota_exceeded",
        None,
        1,
        1,
        1,
        0,
    ),
    (
        "x",
        "2026-11-21T00:00:00+00:00",
        "ok",
        None,
        None,
        None,
        2,
        0,
        2,
        2,
    ),
]

# `xpst_analytics` with `live=false`. `live: true` is the network half and is
# NOT captured: it would run a real collection against every platform API.
ANALYTICS_CALLS = [
    ("xpst_analytics", {}),
    # The filter narrows `posts` and `platforms`; the outcome report still
    # covers every platform.
    ("xpst_analytics", {"platform": "x"}),
    ("xpst_analytics", {"platform": "nope"}),
    # An empty string is falsy, so it does not filter.
    ("xpst_analytics", {"platform": ""}),
    # A truthy non-string becomes a SQLite bind parameter that matches no TEXT
    # column, so the filtered view is empty.
    ("xpst_analytics", {"platform": 5}),
    ("xpst_analytics", {"live": False}),
]

# The `writers` scenario's starting profile. YouTube is connected (so
# `xpst_disconnect` has something to remove) and Messenger has comment
# auto-reply configured — a setting `config.save()` does NOT serialize, so the
# first `messenger_set_rules` call drops it. That is the shipped behaviour and
# the scenario exists to pin it.
WRITERS_CONFIG = """\
version: 4
accounts:
  youtube:
    enabled: true
    channel_id: chan-parity
  x:
    enabled: true
  messenger:
    enabled: true
    page_id: '1234567890'
    auto_reply: false
    reply_rules:
      old: stale rule
    comment_reply_enabled: true
    comment_platforms:
    - instagram
rate_limits:
  youtube: 9
"""

# The credential-store keys and plain files a connected YouTube profile holds.
# `sessions/x-parity.json` is NOT YouTube's and must survive the disconnect.
WRITERS_CREDENTIALS = {
    "youtube_token": '{"token": "parity-token"}',
    "messenger_page_token": "parity-page-token",
}
WRITERS_FILES = [
    "credentials/youtube_token.json",
    "sessions/youtube-parity.json",
    "sessions/x-parity.json",
]

# The two local writers. Every call is a local file write under the scratch
# profile — no network, no provider, no posting. The order matters: the rules
# calls rewrite `config.yaml` (dropping `comment_reply_enabled`), then the
# disconnects read the rewritten file, and the second YouTube disconnect finds
# nothing left to remove.
WRITER_CALLS = [
    # ── messenger_set_rules ─────────────────────────────────────────────────
    # The happy path: a keyword map plus the catch-all.
    (
        "messenger_set_rules",
        {"rules": {"price": "Here is the price list", "*": "Thanks for reaching out"}},
    ),
    # A non-string reply is `str()`-coerced, and `auto_reply: false` is written.
    ("messenger_set_rules", {"rules": {"price": 5}, "auto_reply": False}),
    # An empty map is falsy, so `rules or {}` keeps it empty; the absent
    # `auto_reply` defaults to True.
    ("messenger_set_rules", {"rules": {}}),
    # A truthy non-object reaches `.items()` and raises.
    ("messenger_set_rules", {"rules": "abc"}),
    # No `rules` at all: the same empty map, `auto_reply` still defaults true.
    ("messenger_set_rules", {}),
    # ── xpst_disconnect ─────────────────────────────────────────────────────
    # The real removal: the store key, the plaintext token file and the
    # `sessions/youtube-*` artifact go; `sessions/x-parity.json` stays.
    ("xpst_disconnect", {"platform": "youtube"}),
    # The same platform again: nothing left to remove, `disabled` is false
    # because the config already says `enabled: false`.
    ("xpst_disconnect", {"platform": "youtube"}),
    # An unknown platform returns the failure document BEFORE touching anything.
    ("xpst_disconnect", {"platform": "nope"}),
    # `args["platform"]` is a hard index: a missing key is a KeyError.
    ("xpst_disconnect", {}),
    # A non-string is simply not a key in `_PLATFORM_CRED_KEYS`, and the failure
    # document interpolates it with `str()`.
    ("xpst_disconnect", {"platform": 5}),
    # Messenger has no plaintext file and no session artifact: only the store
    # key is removed.
    ("xpst_disconnect", {"platform": "messenger"}),
]

#: The instant the `post_dry_run` scenario pins both engines' clocks to:
#: 2026-12-04T03:00Z, milliseconds since the Unix epoch. `TZ=UTC` makes that
#: 03:00 local — outside the 8:00-23:00 posting window — so the composition
#: evaluates the same branch on every runner instead of only during CI's hour.
#: Both engines honour `XPST_NOW_MS` (Python's `anti_bot._get_local_time`, the
#: Rust engine's `xpst_publish::now`).
WINDOW_CLOCK_MS = "1796353200000"

#: 2026-12-04T16:00Z — INSIDE the 8:00-23:00 posting window under `TZ=UTC`.
#:
#: The `batch` scenario's retry publishes through the composition root, which
#: evaluates the window. Pinned inside it so the row records the uploader's own
#: credential sentence instead of a deferral, and so the row is reproducible at
#: any hour rather than only outside CI's working day.
BATCH_CLOCK_MS = "1796400000000"

#: 2026-12-09T09:00Z — OUTSIDE the 8:00-23:00 posting window under
#: `TZ=America/Denver` (02:00 local), for the `batch_run_outside_the_window` row.
#:
#: `WINDOW_CLOCK_MS` is 03:00 UTC, which is 20:00 the PREVIOUS evening in Denver
#: — inside the window, so a row pinned to it would never reach the gate.
OUTSIDE_WINDOW_CLOCK_MS = "1796806800000"


SCENARIOS = [
    # `XPST_MEDIA_ROOTS` is a fixed media root so the `xpst_suggest_caption`
    # rows are a function of a path whose words are identical on both engines.
    # The caption generator treats `video_path` as the transcript TEXT, so a
    # profile-relative path would put the scratch directory's own words in the
    # hashtags and make the fixture machine-dependent.
    {"name": "default", "env": {"XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media"}},
    {
        "name": "readonly",
        "env": {
            "XPST_MCP_READONLY": "1",
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
        },
    },
    {
        "name": "require_confirm",
        "env": {
            "XPST_MCP_REQUIRE_CONFIRM": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
        },
    },
    # The schedule writers are consent-gated, so their real bodies only exist
    # where mutations are allowed. `TZ` is pinned because `ScheduleManager.add`
    # stamps the entry's own zone and renders `scheduled_time_local` in it — a
    # fixture captured on the machine's zone would pin the host, not the engine.
    # The queue is seeded with one deterministic entry so `cancel` has a real
    # target and `list` has something to show.
    {
        "name": "mutations",
        "env": {
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
            "TZ": "America/Denver",
        },
        "seed": {"schedule.json": SEEDED_SCHEDULE},
    },
    # `xpst_analytics` reads the ledger and `state.json` only. The scenario has
    # its own publish records, snapshots and collection runs so every branch of
    # the outcome report is reachable: an unverified platform, a deleted post, a
    # legacy id, a failed collection, a foreign id and a platform with no data.
    {
        "name": "analytics",
        "env": {},
        "seed": {"state.json": json.dumps(ANALYTICS_STATE, indent=2)},
        "snapshots": ANALYTICS_SNAPSHOTS,
        "collection_runs": ANALYTICS_COLLECTION_RUNS,
    },
    # The two local writers. Both are consent-gated, so the scenario allows
    # mutations; both rewrite `config.yaml`, so the profile starts from a seeded
    # one and the resulting bytes are recorded (`config_yaml_after`) for the
    # Rust test to compare after it replays the same calls.
    {
        "name": "writers",
        "env": {"XPST_MCP_ALLOW_MUTATIONS": "1"},
        "seed": {"config.yaml": WRITERS_CONFIG},
        "credentials": WRITERS_CREDENTIALS,
        "files": WRITERS_FILES,
        # Only this scenario's config is a SAVE document. Every other scenario
        # has the first-run `DEFAULT_CONFIG` the Python server materializes at
        # startup, which is a different document with a different key order.
        "record_config": True,
    },
    # `xpst_post`'s dry run. The tool is consent-gated (it posts to real
    # accounts without `dry_run`), so the scenario allows mutations and the
    # calls carry `"dry_run": true` — the consent tier is a property of the
    # tool, not of one call. The clock is pinned (`XPST_NOW_MS`) so the posting
    # window is evaluated at a chosen instant rather than at whatever hour the
    # capture ran: the tool's document does not carry the `deferral` note, but
    # the composition still evaluates the window, and a row that depended on
    # the runner's hour would pass for nine hours a day.
    {
        "name": "post_dry_run",
        "env": {
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
            "TZ": "UTC",
            "XPST_NOW_MS": WINDOW_CLOCK_MS,
        },
    },
    # `xpst_auth_status` on a profile that HOLDS credentials, so the tool's
    # document is not just the fresh-install one. Two shapes the default
    # scenario cannot reach:
    #
    # * a DISABLED provider whose stored credential is dead — the collector
    #   probes it read-only and records `details.stored_credential`, which is
    #   what `credential_health.disabled_but_dead` is built from;
    # * a browser-session credential (X in `cookies` mode), which the read-only
    #   identity endpoint cannot use.
    #
    # The credential paths are absolute (`<PROFILE>/...`) because the shipped
    # `_fix_legacy_paths` rewrites a `~/.xpst/` prefix to the config directory,
    # which is the profile itself here.
    {
        "name": "auth_status",
        "env": {},
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: false\n"
                "    token_file: <PROFILE>/credentials/youtube_token.json\n"
                "  x:\n"
                "    enabled: true\n"
                "    auth_mode: cookies\n"
                "    cookies_file: <PROFILE>/credentials/x_cookies.json\n"
            ),
            "credentials/youtube_token.json": '{"refresh_token": "r"}',
            "credentials/x_cookies.json": '{"auth_token": "parity", "ct0": "parity"}',
        },
    },
    # `xpst_auth_status` on a profile whose stored YouTube token has EXPIRED.
    # The shipped collector refreshes before it calls `channels.list` (the
    # refresh fails on a synthetic client id) and answers its own sentence; the
    # Rust probe never refreshes, so it answers `expired` from the stored expiry
    # alone. Same verdict, same sentence, same `unverifiable` bucket — and no
    # request from either engine.
    #
    # `expires_in_seconds` and `days_left` are `expiry - now`, so they are the
    # only wall-clock values in the document.
    {
        "name": "auth_status_expired",
        "env": {},
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: true\n"
                "    token_file: <PROFILE>/credentials/youtube_token.json\n"
            ),
            "credentials/youtube_token.json": json.dumps(
                {
                    "token": "synthetic-access-token",
                    "refresh_token": "synthetic-refresh-token",
                    "token_uri": "https://oauth2.googleapis.com/token",
                    "client_id": "synthetic-client-id.apps.googleusercontent.com",
                    "client_secret": "synthetic-client-secret",
                    "scopes": ["https://www.googleapis.com/auth/youtube.upload"],
                    "expiry": "2020-01-01T00:00:00Z",
                }
            ),
        },
    },
    {
        "name": "auth_status_future_expiry",
        "env": {},
        # Both engines reach a provider here: Python refreshes the still-valid
        # stored token first, the Rust probe sends it to `channels.list`.
        # `dead_endpoints` pins the token's `token_uri` (through the seed) and
        # every provider host at a refused loopback port, so neither leaves the
        # machine.
        "dead_endpoints": True,
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: true\n"
                "    token_file: <PROFILE>/credentials/youtube_token.json\n"
            ),
            "credentials/youtube_token.json": json.dumps(
                {
                    "token": "synthetic-bogus-access-token",
                    "refresh_token": "synthetic-refresh-token",
                    "token_uri": "<DEAD_ENDPOINT>/token",
                    "client_id": "synthetic-client-id.apps.googleusercontent.com",
                    "client_secret": "synthetic-client-secret",
                    "scopes": ["https://www.googleapis.com/auth/youtube.upload"],
                    "expiry": "2030-01-01T00:00:00Z",
                }
            ),
        },
    },
    # `xpst_auth_status` on the two shapes round 6 found the CLI diverging on,
    # so the TOOL's document is pinned too:
    #
    # * X in `api_v2` with the OAuth 1.0a quartet and no bearer token — the
    #   shape `xpst connect x` writes. `_check_health_api_v2` signs
    #   `GET /2/users/me` with `AsyncOAuth1Client`; the Rust probe signs the same
    #   call with the same quartet.
    # * a self-hosted Bluesky PDS, whose `accounts.bluesky.service` the Rust
    #   config view used to drop (the captured defaults had no `service` key),
    #   so the probe went to `bsky.social` and got a real 401.
    #
    # `dead_endpoints` pins `XPST_X_API_BASE` and `XPST_BLUESKY_SERVICE` at a
    # refused loopback port on both sides, so the whole document byte-compares
    # and no packet leaves the machine.
    # The batch tools. `XPST_MCP_ALLOW_MUTATIONS=1` because all three are
    # consent-gated; every call is a refusal or a dry run, so nothing posts.
    # `XPST_FFPROBE_PATH` is a stub so the retry's media probe is a property of
    # the fixture rather than of the runner's ffprobe build.
    {
        "name": "batch",
        "env": {
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            # The live-publish guard is a per-process switch and the MCP server
            # is one process: the batch tools publish for real here (to a profile
            # with no credential, so every upload fails with the uploader's own
            # sentence). The refusal is pinned by the CLI rows and
            # `crates/xpst-cli/tests/live_guard.rs`.
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
            "XPST_FFPROBE_PATH": "<PROFILE>/bin/ffprobe",
            "XPST_FFMPEG_PATH": "<PROFILE>/bin/ffmpeg",
            # The retry publishes through the composition root, which evaluates
            # the 08:00-23:00 posting window. Pinned INSIDE the window so the
            # row records the uploader's own credential sentence rather than a
            # deferral, and so it is reproducible at any hour.
            "XPST_NOW_MS": BATCH_CLOCK_MS,
        },
        "seed": {
            "config.yaml": BATCH_CONFIG,
            "state.json": BATCH_STATE,
            "downloads/tiktok_111.mp4": "x" * 64,
            "downloads/tiktok_333.txt": "not a video",
            "bin/ffprobe": BATCH_FFPROBE_STUB,
        },
        "executable": ["bin/ffprobe"],
    },
    # `xpst_run` on a profile whose source ANSWERS: the tool downloads the
    # candidate and attempts the upload, then the dry run sees the record the
    # live run wrote under the RAW source id and selects nothing. The first call
    # is the defect this scenario exists for (publishing the item URL left
    # `downloads/` empty and every destination `REMOTE_MEDIA_UNSUPPORTED`).
    {
        "name": "batch_run",
        "env": {
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            # The live-publish guard is a per-process switch and the MCP server
            # is one process, so the scenario sets it: the batch tools publish
            # for real here (to a profile with no credential, so every upload
            # fails with the uploader's own sentence). The refusal is pinned by
            # the CLI rows and `crates/xpst-cli/tests/live_guard.rs`.
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
            "XPST_FFPROBE_PATH": "<PROFILE>/bin/ffprobe",
            "XPST_FFMPEG_PATH": "<PROFILE>/bin/ffmpeg",
            "XPST_YTDLP_PATH": "<PROFILE>/bin/yt-dlp",
            "XPST_NOW_MS": BATCH_CLOCK_MS,
        },
        "seed": {
            "config.yaml": BATCH_RUN_CONFIG,
            "bin/ffprobe": BATCH_FFPROBE_STUB,
            "bin/yt-dlp": BATCH_YTDLP_STUB,
            # Two records from DIFFERENT sources, both missing YouTube, both with
            # their file present: `xpst_backfill {"source": ...}` must attempt
            # exactly the matching one. (The live `xpst_run` above adds a third,
            # whose failed-attempt record carries `source_platform: ""`.)
            "state.json": BATCH_RUN_STATE,
            "downloads/ttclip.mp4": "x" * 64,
            "downloads/ytclip.mp4": "x" * 64,
        },
        "executable": ["bin/ffprobe", "bin/yt-dlp"],
    },
    {
        # The anti-bot gate on the MCP batch surface, OUTSIDE the window and in a
        # real zone. The shipped `check_and_post` → `_process_video` reaches
        # `upload_to_platform` with `ignore_window=False`, so every destination
        # fails with `Outside posting hours (8am-11pm), deferred` and nothing is
        # queued; `metadata.resume_after` is `next_posting_time().isoformat()`, a
        # LOCAL datetime (`2026-12-09T08:00:00-07:00`). The Rust engine rendered
        # it in UTC and reported `exit_code: 10` for a batch the shipped engine
        # exits 0 on. Every other batch row runs under `TZ=UTC` inside the
        # window, where both defects are invisible.
        "name": "batch_run_outside_the_window",
        "env": {
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
            "XPST_FFPROBE_PATH": "<PROFILE>/bin/ffprobe",
            "XPST_FFMPEG_PATH": "<PROFILE>/bin/ffmpeg",
            "XPST_YTDLP_PATH": "<PROFILE>/bin/yt-dlp",
            "XPST_NOW_MS": OUTSIDE_WINDOW_CLOCK_MS,
            "TZ": "America/Denver",
        },
        "seed": {
            "config.yaml": BATCH_RUN_CONFIG,
            "bin/ffprobe": BATCH_FFPROBE_STUB,
            "bin/yt-dlp": BATCH_YTDLP_STUB,
            "state.json": BATCH_RUN_OUTSIDE_STATE,
            "downloads/ttclip.mp4": "x" * 64,
            "downloads/ttfail.mp4": "x" * 64,
        },
        "executable": ["bin/ffprobe", "bin/yt-dlp"],
        # The batch tools' real effect is the FILE: the shipped
        # `post_manual`/`post_text` end with `self.state.save()`, so every one of
        # these three calls materialises `state.json` even though the gate
        # refused every destination. The MCP fixture had no file assertion at
        # all, so a server that wrote nothing passed.
        "record_state": True,
        "calls": [
            # The live run: the gate answers, nothing is queued, exit 0.
            ("xpst_run", {}),
            # The same gate on `backfill`, whose candidate is selected from state.
            ("xpst_backfill", {"platforms": ["youtube"], "source": "tiktok"}),
            # …and on the retry, which reports `attempted: true`, `posted: false`
            # and `RETRY_FAILED` carrying the gate's own sentence.
            ("xpst_failures_retry", {"video_id": "tiktok:111", "platform": "youtube"}),
        ],
    },
    {
        "name": "batch_run_bluesky_only",
        "env": {
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
            "XPST_FFPROBE_PATH": "<PROFILE>/bin/ffprobe",
            "XPST_FFMPEG_PATH": "<PROFILE>/bin/ffmpeg",
            "XPST_YTDLP_PATH": "<PROFILE>/bin/yt-dlp",
            "XPST_NOW_MS": BATCH_CLOCK_MS,
        },
        "seed": {
            "config.yaml": BATCH_BLUESKY_CONFIG,
            "bin/ffprobe": BATCH_FFPROBE_STUB,
            "bin/yt-dlp": BATCH_YTDLP_STUB,
        },
        "executable": ["bin/ffprobe", "bin/yt-dlp"],
        "record_state": True,
        "calls": BATCH_BLUESKY_CALLS,
    },
    {
        "name": "batch_run_no_destinations",
        "env": {
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
            "XPST_FFPROBE_PATH": "<PROFILE>/bin/ffprobe",
            "XPST_FFMPEG_PATH": "<PROFILE>/bin/ffmpeg",
            "XPST_YTDLP_PATH": "<PROFILE>/bin/yt-dlp",
            "XPST_NOW_MS": BATCH_CLOCK_MS,
        },
        "seed": {
            "config.yaml": BATCH_NOTHING_CONFIG,
            "bin/ffprobe": BATCH_FFPROBE_STUB,
            "bin/yt-dlp": BATCH_YTDLP_STUB,
        },
        "executable": ["bin/ffprobe", "bin/yt-dlp"],
        "calls": BATCH_NOTHING_CALLS,
    },
    {
        "name": "batch_run_partial",
        "env": {
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
            "XPST_FFPROBE_PATH": "<PROFILE>/bin/ffprobe",
            "XPST_FFMPEG_PATH": "<PROFILE>/bin/ffmpeg",
            "XPST_YTDLP_PATH": "<PROFILE>/bin/yt-dlp",
            "XPST_NOW_MS": BATCH_CLOCK_MS,
        },
        "seed": {
            "config.yaml": BATCH_PARTIAL_CONFIG,
            "bin/ffprobe": BATCH_FFPROBE_STUB,
            "bin/yt-dlp": BATCH_YTDLP_STUB,
            "state.json": BATCH_PARTIAL_STATE,
            "downloads/ttclip.mp4": "x" * 64,
        },
        "executable": ["bin/ffprobe", "bin/yt-dlp"],
        "record_state": True,
        "calls": BATCH_PARTIAL_CALLS,
    },
    {
        "name": "batch_run_video_and_text",
        "env": {
            "XPST_MCP_ALLOW_MUTATIONS": "1",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_MEDIA_ROOTS": "/tmp/xpst-parity-media",
            "XPST_FFPROBE_PATH": "<PROFILE>/bin/ffprobe",
            "XPST_FFMPEG_PATH": "<PROFILE>/bin/ffmpeg",
            "XPST_YTDLP_PATH": "<PROFILE>/bin/yt-dlp",
            "XPST_NOW_MS": BATCH_CLOCK_MS,
        },
        "seed": {
            "config.yaml": BATCH_VIDEO_AND_TEXT_CONFIG,
            "bin/ffprobe": BATCH_FFPROBE_STUB,
            "bin/yt-dlp": BATCH_YTDLP_STUB,
        },
        "executable": ["bin/ffprobe", "bin/yt-dlp"],
        "calls": BATCH_VIDEO_AND_TEXT_CALLS,
    },
    {
        "name": "auth_status_x_oauth1_and_self_hosted_pds",
        "env": {},
        "dead_endpoints": True,
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  x:\n"
                "    enabled: true\n"
                "    auth_mode: api_v2\n"
                "    api_key: synthetic-api-key\n"
                "    api_secret: synthetic-api-secret\n"
                "    access_token: synthetic-access-token\n"
                "    access_token_secret: synthetic-access-token-secret\n"
                "  bluesky:\n"
                "    enabled: true\n"
                "    identifier: someone.test\n"
                "    service: <DEAD_ENDPOINT>\n"
            ),
        },
        "credentials": {"bluesky_app_password": "synthetic-app-password"},
    },
]


def network_probe_env(env: dict[str, str]):
    """Point the YouTube identity endpoint at a loopback port that refuses.

    `auth_status_future_expiry` is the one MCP row whose Rust probe SENDS a
    request (Python refreshes first and never gets there). A socket that is
    BOUND but never listening gives the probe an immediate ECONNREFUSED — a
    `network` verdict, deterministic and offline. A listening socket would
    accept and then hang until the 90 s probe ceiling, which is neither fast
    nor a verdict. The port is injected at replay time, never recorded.
    """
    import socket

    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("127.0.0.1", 0))
    env["XPST_YOUTUBE_API_BASE"] = f"http://127.0.0.1:{sock.getsockname()[1]}"
    return sock


#: The dead loopback base a `dead_endpoints` row pins every provider host to.
#:
#: Port 1 is `tcpmux`, which nothing on a build runner listens on, so a connect
#: is refused immediately and identically everywhere — no packet leaves the
#: machine and no DNS lookup happens. The local-surface capture pins the same
#: value, and a row's seeded token document names it as its `token_uri` through
#: the `<DEAD_ENDPOINT>` token.
DEAD_ENDPOINT = "http://127.0.0.1:1"

def dead_endpoint_env(env: dict[str, str]) -> None:
    """Point every provider host at [`DEAD_ENDPOINT`].

    `auth_status_future_expiry` reaches a provider on BOTH sides: Python's
    `_get_service_direct` refreshes against the token document's `token_uri`
    before it calls `channels.list`, and the Rust probe sends the stored token
    to `channels.list`. Pinning the token's `token_uri` (through the seed) and
    `XPST_YOUTUBE_API_BASE` (here) keeps both on the machine, so the row is a
    property of the engines rather than of the runner's network.
    """
    env["XPST_GRAPH_API_BASE"] = DEAD_ENDPOINT
    env["XPST_YOUTUBE_API_BASE"] = DEAD_ENDPOINT
    env["XPST_BLUESKY_SERVICE"] = DEAD_ENDPOINT
    env["XPST_X_API_BASE"] = DEAD_ENDPOINT


def mask_clock(value, keys: list[str]):
    """Replace the value of any named key, at any depth, with `<CLOCK>`.

    A `null` is left alone: "never stamped" is a fact worth comparing, and
    masking it would hide a step that stopped being touched. A non-string is
    masked too — `xpst_analytics` reports `staleness_hours` as a float measured
    from the wall clock, and a string-only mask would leave it drifting.
    """
    if isinstance(value, dict):
        return {
            key: ("<CLOCK>" if key in keys and item is not None else mask_clock(item, keys))
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [mask_clock(item, keys) for item in value]
    return value


def mask_any_depth(value, keys: list[str]):
    """Replace the value of any named key, at any depth, with `<CLOCK>`.

    The same rule as [`mask_clock`] — a `null` is left alone so "never stamped"
    is still compared — but the marker is `<CLOCK>` and the keys are the ones a
    payload stamps on every entry rather than the ones a writer mints.
    """
    if isinstance(value, dict):
        return {
            key: ("<CLOCK>" if key in keys and item is not None else mask_any_depth(item, keys))
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [mask_any_depth(item, keys) for item in value]
    return value


def scrub_profile(text: str, profile: Path) -> str:
    """Replace the scratch profile's path with `<PROFILE>`, and the fragments of
    it that survive a `[.!?]` split with `<PROFILE-FRAGMENT>`.

    `xpst_suggest_caption` passes `video_path` as the transcript TEXT, and the
    caption generator splits that text on `[.!?]`. A path under a dotted home
    directory therefore reaches the payload as fragments of itself rather than
    as one string, so replacing only the whole path would leave the random
    temp-dir name in the fixture. The Rust test applies the same scrub to its
    own output, so the comparison stays a byte comparison.
    """
    root = str(profile)
    text = text.replace(root, "<PROFILE>")
    fragments = [part for part in re.split(r"[.!?]+", root) if len(part.strip()) > 10]
    for fragment in sorted(fragments, key=len, reverse=True):
        text = text.replace(fragment, "<PROFILE-FRAGMENT>")
    return text


def mask_state_clock_keys(text: str) -> str:
    """Replace the three WALL-CLOCK keys in a recorded `state.json` with `<CLOCK>`.

    `health.last_check` is `datetime.now()` in the shipped engine, so a capture
    that recorded it would never re-capture byte-identically. The Rust replay
    (`crates/xpst-cli/tests/mcp_stdio.rs::mask_keys`) masks the same three keys
    before it compares, so masking here keeps the fixture reproducible without
    weakening the assertion — every other byte of the document is still compared.
    """
    try:
        payload = json.loads(text)
    except json.JSONDecodeError:
        return text

    def walk(value):
        if isinstance(value, dict):
            for key, item in value.items():
                if key in (
                    "last_check",
                    "last_wake_check",
                    "last_error_at",
                    # A batch attempt stamps the record it wrote: `downloaded_at`
                    # and `last_attempt` are `datetime.now()` on the shipped
                    # engine, and every failure entry's `timestamp` is the same
                    # clock. Recording them made a re-capture differ on every
                    # run (measured: two consecutive captures of
                    # `batch_run_partial` differed only in these stamps).
                    "downloaded_at",
                    "last_attempt",
                    "timestamp",
                ) and item is not None:
                    value[key] = "<CLOCK>"
                else:
                    walk(item)
        elif isinstance(value, list):
            for item in value:
                walk(item)

    walk(payload)
    return json.dumps(payload)


def fnv1a64(text: str) -> str:
    value = 0xCBF29CE484222325
    for byte in text.encode("utf-8"):
        value ^= byte
        value = (value * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return f"{value:016x}"


def requests_for(scenario: str) -> list[dict]:
    steps = [
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "xpst-parity-capture", "version": "0"},
            },
        },
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
    ]
    if scenario == "default":
        for index, (tool, arguments) in enumerate(READ_ONLY_CALLS, start=10):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
        steps.append(
            {
                "jsonrpc": "2.0",
                "id": 100,
                "method": "tools/call",
                "params": {"name": "xpst_post", "arguments": POST_ARGUMENTS},
            }
        )
        steps.append(
            {
                "jsonrpc": "2.0",
                "id": 101,
                "method": "tools/call",
                "params": {"name": "xpst_not_a_tool", "arguments": {}},
            }
        )
        for index, (tool, arguments) in enumerate(MUTATING_CALLS, start=110):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "mutations":
        # The schedule writers, and nothing else: `xpst_post` would be a real
        # upload attempt, and this scenario exists to reach the handlers.
        for index, (tool, arguments) in enumerate(SCHEDULE_WRITE_CALLS, start=200):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "writers":
        for index, (tool, arguments) in enumerate(WRITER_CALLS, start=400):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "analytics":
        # `live=false` only: `live=true` would run a real collection against
        # every platform API.
        for index, (tool, arguments) in enumerate(ANALYTICS_CALLS, start=300):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "post_dry_run":
        # The dry-run half of `xpst_post`: a text post, a media post with a
        # real file, a request with nothing to post, and the live half (which
        # must answer `not_implemented`).
        for index, arguments in enumerate(POST_DRY_RUN_CALLS, start=600):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": "xpst_post", "arguments": arguments},
                }
            )
    elif scenario == "batch_run":
        for index, (tool, arguments) in enumerate(BATCH_RUN_CALLS, start=720):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "batch_run_outside_the_window":
        for index, (tool, arguments) in enumerate(
            BATCH_RUN_OUTSIDE_CALLS, start=760
        ):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "batch_run_bluesky_only":
        for index, (tool, arguments) in enumerate(BATCH_BLUESKY_CALLS, start=780):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "batch_run_no_destinations":
        for index, (tool, arguments) in enumerate(BATCH_NOTHING_CALLS, start=790):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "batch_run_partial":
        for index, (tool, arguments) in enumerate(BATCH_PARTIAL_CALLS, start=795):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "batch_run_video_and_text":
        for index, (tool, arguments) in enumerate(BATCH_VIDEO_AND_TEXT_CALLS, start=798):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "batch":
        for index, (tool, arguments) in enumerate(BATCH_CALLS, start=700):
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": index,
                    "method": "tools/call",
                    "params": {"name": tool, "arguments": arguments},
                }
            )
    elif scenario == "auth_status":
        # The live authentication report on a profile that HOLDS credentials:
        # a disabled provider with a dead stored credential, and a browser
        # cookie session the read-only identity endpoint cannot use.
        steps.append(
            {
                "jsonrpc": "2.0",
                "id": 500,
                "method": "tools/call",
                "params": {"name": "xpst_auth_status", "arguments": {}},
            }
        )
    elif scenario == "auth_status_expired":
        # The same tool on a profile whose stored token has expired: the
        # `expired` verdict and the `unverifiable` bucket, with no request.
        steps.append(
            {
                "jsonrpc": "2.0",
                "id": 510,
                "method": "tools/call",
                "params": {"name": "xpst_auth_status", "arguments": {}},
            }
        )
    elif scenario == "auth_status_future_expiry":
        # The same tool on a profile whose stored token has NOT expired: Python
        # refreshes first and reports the refresh's failure, the Rust probe
        # sends the token and reports the provider's answer. Every verdict field
        # agrees; the sentence is masked for this scenario only.
        steps.append(
            {
                "jsonrpc": "2.0",
                "id": 520,
                "method": "tools/call",
                "params": {"name": "xpst_auth_status", "arguments": {}},
            }
        )
    elif scenario == "auth_status_x_oauth1_and_self_hosted_pds":
        # The same tool on the two shapes round 6 found the CLI diverging on: an
        # X OAuth 1.0a quartet (signed `GET /2/users/me`) and a self-hosted
        # Bluesky PDS. Both hosts are pinned at a refused loopback port, so the
        # whole document byte-compares.
        steps.append(
            {
                "jsonrpc": "2.0",
                "id": 530,
                "method": "tools/call",
                "params": {"name": "xpst_auth_status", "arguments": {}},
            }
        )
    else:
        steps.append(
            {
                "jsonrpc": "2.0",
                "id": 100,
                "method": "tools/call",
                "params": {"name": "xpst_post", "arguments": POST_ARGUMENTS},
            }
        )
        if scenario == "readonly":
            # `xpst_byo_app` is not consent-gated, so a store call still works
            # under `XPST_MCP_READONLY=1`. Pinning that here is what keeps the
            # tool out of `_MUTATING_TOOLS` on purpose rather than by accident.
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": 110,
                    "method": "tools/call",
                    "params": {
                        "name": "xpst_byo_app",
                        "arguments": {
                            "platform": "tiktok",
                            "app_id": "awparity1234",
                            "app_secret": "parity-secret-2",
                        },
                    },
                }
            )
            # The setup transaction is the other deliberate carve-out: first-run
            # onboarding happens before an operator opts into mutations, so
            # `xpst_setup_start` must still work with mutations disabled.
            steps.append(
                {
                    "jsonrpc": "2.0",
                    "id": 120,
                    "method": "tools/call",
                    "params": {"name": "xpst_setup_start", "arguments": {}},
                }
            )
    ids = [step["id"] for step in steps if "id" in step]
    if len(ids) != len(set(ids)):
        raise SystemExit(f"scenario {scenario!r}: duplicate step ids {sorted(ids)}")
    return steps


def run_scenario(python: str, scenario: dict) -> dict:
    profile = Path(tempfile.mkdtemp(prefix=f"xpst-mcp-{scenario['name']}-"))
    (profile / "state.json").write_text(json.dumps(STATE), encoding="utf-8")
    for name in SEED_DIRS:
        (profile / name).mkdir(parents=True, exist_ok=True)
    for name, body in HELPER_SCRIPTS.items():
        path = profile / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body, encoding="utf-8")
        path.chmod(0o755)
    for name, body in SEED_FILES.items():
        (profile / name).write_text(body, encoding="utf-8")
    # Scenario-specific seed files (the `mutations` queue). Written verbatim so
    # the fixture records exactly what both engines start from; `<PROFILE>` is
    # the one substitution, for a config that must name an absolute credential
    # path (the shipped `_fix_legacy_paths` rewrites a `~/.xpst/` prefix to the
    # config directory, which is the profile itself here).
    for name, body in scenario.get("seed", {}).items():
        target = profile / name
        target.parent.mkdir(parents=True, exist_ok=True)
        # A scenario that seeds `state.json` REPLACES the shared document
        # instead of being overwritten by it. The shared `STATE` is written
        # above (every scenario needs *a* state), so a scenario-specific one
        # has to win — otherwise the `batch` scenario's three failure records
        # were silently replaced by the shared two, and `xpst_failures_retry`
        # answered `VIDEO_NOT_FOUND` for a record the fixture declared.
        if name == "state.json":
            continue
        target.write_text(
            body.replace("<PROFILE>", str(profile)).replace(
                "<DEAD_ENDPOINT>", DEAD_ENDPOINT
            ),
            encoding="utf-8",
        )
    # The scenario's own `state.json`, when it declares one (see the skip
    # above): written after the shared document so it is the one both engines
    # read.
    if "state.json" in scenario.get("seed", {}):
        (profile / "state.json").write_text(
            scenario["seed"]["state.json"]
            .replace("<PROFILE>", str(profile))
            .replace("<DEAD_ENDPOINT>", DEAD_ENDPOINT),
            encoding="utf-8",
        )
    # The encrypted store the `writers` scenario disconnects from, written
    # through the shipped `CredentialStore` so the key derivation is the
    # engine's.
    for key, value in scenario.get("credentials", {}).items():
        from xpst.utils.credentials import CredentialStore

        CredentialStore(str(profile)).store(key, value)
    for name in scenario.get("files", []):
        path = profile / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("parity", encoding="utf-8")

    # The knowledge workspace (`~/.xpst/knowledge/default`, since HOME is the
    # profile) and its transcripts.
    workspace = profile / ".xpst" / "knowledge" / "default"
    (workspace / "transcripts").mkdir(parents=True, exist_ok=True)
    (workspace / "areas.json").write_text(json.dumps(KNOWLEDGE_AREAS), encoding="utf-8")
    for name, body in TRANSCRIPTS.items():
        (workspace / "transcripts" / f"{name}.json").write_text(
            json.dumps(body), encoding="utf-8"
        )

    # Follower snapshots, through the shipped store so the schema is the
    # engine's. `record_followers()` stamps `now`, so the rows are written with
    # explicit timestamps instead — a fixture whose `captured_at` moved on every
    # capture would pin the clock, not the engine.
    from xpst.analytics_store import AnalyticsStore

    store = AnalyticsStore(profile / "analytics.db")
    with store._connect() as connection:
        for platform, count, captured_at in FOLLOWER_SNAPSHOTS:
            connection.execute(
                "INSERT OR REPLACE INTO follower_snapshots "
                "(platform, count, captured_at) VALUES (?, ?, ?)",
                (platform, count, captured_at),
            )
        # The scenario's snapshot rows, or the shared set. A scenario that
        # carries its own (`analytics`) REPLACES the shared rows rather than
        # adding to them, so its ledger is exactly what it declares.
        # `(platform, post_id, captured_at, views, likes, comments, shares,
        # collection_status, extra)` — the status and the `extra` JSON are what
        # make the failed-collection and capability-metric branches reachable.
        for row in scenario.get("snapshots", METRIC_SNAPSHOTS):
            platform, post_id, captured_at, views, likes, comments, shares = row[:7]
            status = row[7] if len(row) > 7 else None
            extra = row[8] if len(row) > 8 else None
            connection.execute(
                "INSERT OR REPLACE INTO metric_snapshots "
                "(platform, post_id, captured_at, views, likes, comments, shares, "
                "collection_status, extra) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (platform, post_id, captured_at, views, likes, comments, shares, status, extra),
            )
        # `(platform, captured_at, status, error, reason, detail, attempted,
        # failures, requested, collected)` — the persisted collection ledger
        # `_collection_status` reads when this process has not collected.
        for run in scenario.get("collection_runs", []):
            connection.execute(
                "INSERT OR REPLACE INTO analytics_collection_runs "
                "(platform, captured_at, status, error, reason, detail, attempted, "
                "failures, requested, collected) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                run,
            )
    for content_hash, video_id, caption, source_url, created_at, platforms in CROSS_POST_GROUPS:
        with store._connect() as connection:
            connection.execute(
                "INSERT OR REPLACE INTO cross_post_groups "
                "(content_hash, video_id, caption, source_url, created_at, platforms_json) "
                "VALUES (?, ?, ?, ?, ?, ?)",
                (
                    content_hash,
                    video_id,
                    caption,
                    source_url,
                    created_at,
                    json.dumps(platforms, default=str),
                ),
            )

    env = dict(os.environ)
    env["PYTHONPATH"] = str(ROOT / "src")
    env["XPST_CONFIG_DIR"] = str(profile)
    env["HOME"] = str(profile)
    for name in list(env):
        if name.startswith("XPST_") and name != "XPST_CONFIG_DIR":
            del env[name]
    env.update(scenario["env"])
    env["XPST_FFMPEG_PATH"] = str(profile / "bin" / "ffmpeg")
    env["XPST_FFPROBE_PATH"] = str(profile / "bin" / "ffprobe")
    env["XPST_YTDLP_PATH"] = str(profile / "bin" / "yt-dlp")
    # A scenario that reaches a provider's identity endpoint must not depend on
    # the runner's network. `auth_status_future_expiry` is the one row whose
    # Rust probe SENDS a request (Python refreshes first and never gets there),
    # so its YouTube endpoint is pointed at a loopback port that refuses the
    # connection: an immediate ECONNREFUSED, which is a `network` verdict —
    # deterministic, offline, and the same on every runner. The verdict fields
    # are masked for that scenario and pinned Rust-side.
    listener = None
    if scenario.get("network_probe"):
        listener = network_probe_env(env)
    if scenario.get("dead_endpoints"):
        dead_endpoint_env(env)

    steps = requests_for(scenario["name"])
    process = subprocess.Popen(
        [python, "-m", "xpst", "mcp", "start"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        text=True,
    )
    assert process.stdin is not None and process.stdout is not None
    assert process.stderr is not None
    for step in steps:
        # `<PROFILE>` in a recorded argument is the profile's real path on the
        # wire, so the fixture stays machine-independent without the server ever
        # seeing a placeholder.
        process.stdin.write(json.dumps(step).replace("<PROFILE>", str(profile)) + "\n")
    process.stdin.flush()

    expected = {step["id"] for step in steps if "id" in step}
    responses: dict[int, dict] = {}
    while len(responses) < len(expected):
        line = process.stdout.readline()
        if not line:
            break
        message = json.loads(line)
        if message.get("id") in expected:
            responses[message["id"]] = message
    process.stdin.close()
    process.wait(timeout=60)
    stderr = process.stderr.read()
    if listener is not None:
        listener.close()

    missing = expected - set(responses)
    if missing:
        raise SystemExit(
            f"scenario {scenario['name']}: no response for {sorted(missing)}\n{stderr[-2000:]}"
        )

    recorded = []
    for step in steps:
        if "id" not in step:
            continue
        message = responses[step["id"]]
        result = message.get("result", {})
        if step["method"] == "tools/list":
            tools = result["tools"]
            recorded.append(
                {
                    "id": step["id"],
                    "method": "tools/list",
                    "count": len(tools),
                    "names": [tool["name"] for tool in tools],
                    "digest": fnv1a64(
                        json.dumps(tools, sort_keys=True)
                    ),
                }
            )
            continue
        if step["method"] == "tools/call":
            tool = step["params"]["name"]
            text = scrub_profile(result["content"][0]["text"], profile)
            # The renderer's observable shape: `indent=2` is multi-line, compact
            # is one line. Recorded from the RAW text, before any masking, because
            # a masked body is re-rendered compact and would hide a renderer
            # regression.
            multiline = "\n" in text
            mask_fields = MASK_FIELDS.get(tool, [])
            if mask_fields:
                try:
                    payload = json.loads(text)
                except json.JSONDecodeError:
                    raise SystemExit(f"step {step['id']} ({tool}) is not JSON: {text[:400]!r}")
                for field in mask_fields:
                    if field in payload:
                        payload[field] = "<CLOCK>"
                text = json.dumps(payload, default=str)
            mask_checks = MASK_CHECKS.get(tool, [])
            if mask_checks:
                payload = json.loads(text)
                for check in payload.get("readiness", {}).get("checks", []):
                    if check.get("id") in mask_checks:
                        check["message"] = "<ENV>"
                        check["details"] = "<ENV>"
                text = json.dumps(payload, default=str)
            mask_keys = MASK_KEYS.get(tool, [])
            if mask_keys:
                # A handler that raised serves `Error: <sentence>`, not JSON;
                # there is nothing to mask in it.
                try:
                    payload = json.loads(text)
                except json.JSONDecodeError:
                    payload = None
                if payload is not None:
                    text = json.dumps(mask_clock(payload, mask_keys), default=str)
            any_depth = MASK_KEYS_ANY_DEPTH.get(tool, [])
            if any_depth:
                try:
                    payload = json.loads(text)
                except json.JSONDecodeError:
                    payload = None
                if payload is not None:
                    text = json.dumps(mask_any_depth(payload, any_depth), default=str)
            # A scenario-specific mask, applied after the tool-wide one: the
            # same tool serves a different document on a different profile.
            scenario_any_depth = SCENARIO_MASK_KEYS_ANY_DEPTH.get(
                (scenario["name"], tool), []
            )
            if scenario_any_depth:
                try:
                    payload = json.loads(text)
                except json.JSONDecodeError:
                    payload = None
                if payload is not None:
                    text = json.dumps(
                        mask_any_depth(payload, scenario_any_depth), default=str
                    )
            recorded.append(
                {
                    "id": step["id"],
                    "method": "tools/call",
                    "tool": tool,
                    "arguments": json.loads(
                        json.dumps(step["params"]["arguments"]).replace(str(profile), "<PROFILE>")
                    ),
                    "is_error": bool(result.get("isError")),
                    "mask_checks": mask_checks,
                    "mask_fields": mask_fields,
                    "mask_keys": mask_keys,
                    "mask_keys_any_depth": any_depth,
                    "scenario_mask_keys_any_depth": scenario_any_depth,
                    "multiline": multiline,
                    "text": text,
                }
            )
            continue
        recorded.append(
            {
                "id": step["id"],
                "method": step["method"],
                "result": json.loads(json.dumps(result).replace(str(profile), "<PROFILE>")),
            }
        )

    # The config the scenario left behind. A writer's real effect is the FILE,
    # not the payload: `messenger_set_rules` answers `{ok, auto_reply,
    # reply_rules}` whether or not it wrote anything, so the bytes are what
    # prove the write happened and matched.
    config_after = None
    config_path = profile / "config.yaml"
    if scenario.get("record_config") and config_path.is_file():
        config_after = scrub_profile(config_path.read_text(encoding="utf-8"), profile)

    # The state the scenario left behind. A batch tool's real effect is the
    # FILE, not the payload: the shipped `post_manual`/`post_text` end with
    # `self.state.save()`, so a batch attempt materialises `state.json` even when
    # the anti-bot gate refused every destination. The MCP fixture had NO file
    # assertion at all, which is how a `schedule run` that wrote nothing and a
    # `backfill` that left the seed untouched both passed.
    state_after = None
    state_path = profile / "state.json"
    if scenario.get("record_state") and state_path.is_file():
        state_after = scrub_profile(state_path.read_text(encoding="utf-8"), profile)
        # The three clock keys are WALL-CLOCK stamps (`health.last_check` is
        # `datetime.now()`), so a capture that recorded them would never
        # re-capture byte-identically. The Rust replay masks the same three
        # before it compares, so masking here keeps the fixture reproducible
        # without weakening the assertion.
        state_after = mask_state_clock_keys(state_after)

    recorded_env = dict(scenario["env"])
    recorded_env["XPST_FFMPEG_PATH"] = "<PROFILE>/bin/ffmpeg"
    recorded_env["XPST_FFPROBE_PATH"] = "<PROFILE>/bin/ffprobe"
    recorded_env["XPST_YTDLP_PATH"] = "<PROFILE>/bin/yt-dlp"
    if scenario.get("network_probe"):
        # The port is the listener's, so it is injected at replay time (never
        # recorded, or it would be stale).
        recorded_env["XPST_YOUTUBE_API_BASE"] = "<LOOPBACK>"
    if scenario.get("dead_endpoints"):
        # A fixed loopback port, so it is recorded verbatim: the replay pins the
        # same value and the seeded `token_uri` names it too.
        recorded_env["XPST_GRAPH_API_BASE"] = DEAD_ENDPOINT
        recorded_env["XPST_YOUTUBE_API_BASE"] = DEAD_ENDPOINT
        recorded_env["XPST_BLUESKY_SERVICE"] = DEAD_ENDPOINT
        recorded_env["XPST_X_API_BASE"] = DEAD_ENDPOINT
    record = {
        "name": scenario["name"],
        "env": recorded_env,
        "network_probe": bool(scenario.get("network_probe")),
        "seed": scenario.get("seed", {}),
        # The ledger rows this scenario starts from, recorded so the Rust test
        # replays exactly what the Python server read. A scenario without its
        # own `snapshots` gets the shared set.
        "snapshots": [
            list(row) for row in scenario.get("snapshots", METRIC_SNAPSHOTS)
        ],
        "collection_runs": [list(run) for run in scenario.get("collection_runs", [])],
        "credentials": scenario.get("credentials", {}),
        "files": scenario.get("files", []),
        "config_yaml_after": config_after,
        "state_json_after": state_after,
        "steps": recorded,
    }
    if scenario.get("dead_endpoints"):
        # Recorded only when true, so the other rows keep their shape: the flag
        # is what tells the Rust replay to assert the pinned hosts.
        record["dead_endpoints"] = True
    return record


def main() -> int:
    python = os.environ.get("XPST_PYTHON") or sys.executable
    document = {
        "captured_from": "python -m xpst mcp start (src/xpst/mcp/server.py)",
        "note": (
            "Recorded by xtask/scripts/capture_mcp_stdio.py. `tools/list` is a "
            "count, the ordered names and an FNV-1a digest of the parsed tool "
            "array with sorted keys; every other step is the exact wire body."
        ),
        "scenarios": [run_scenario(python, scenario) for scenario in SCENARIOS],
    }
    if not document["scenarios"]:
        raise SystemExit("refusing to write an empty capture")
    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE.relative_to(ROOT)} ({len(document['scenarios'])} scenarios)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
