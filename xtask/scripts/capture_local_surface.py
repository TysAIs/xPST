#!/usr/bin/env python3
"""Capture the shipped Python engine's answers for the local-surface slice.

Runs the real `xpst` CLI (`src/xpst/cli.py`) against scratch profiles and writes
what it printed, so `crates/xpst-cli/tests/local_surface.rs` can hold the Rust
engine to the shipped behaviour instead of to somebody's reading of it.

    PYTHONPATH=src XPST_PYTHON=<venv>/bin/python python xtask/scripts/capture_local_surface.py

Notes on determinism (the fixture is checked in and runs on every OS):

* the harness pins the four environment variables that can change a rendering
  (`PINNED_ENV`): `TZ`, `LC_ALL`, `LANG` and `PYTHONHASHSEED`. A scenario's
  `env` may override any of them, and the fixture records the block so the Rust
  replay applies exactly the same values;
* every `scheduled_time` in the fixture carries an explicit UTC offset *and* a
  `timezone` field, so `scheduled_time_local` renders identically in any machine
  zone. An entry *without* a `timezone` field renders in the machine zone, which
  is why `TZ` is pinned — `schedule_list_pinned_zone` is the row that proves the
  pin is applied, and `schedule_list_machine_zone` overrides it to prove both
  engines read `TZ` rather than hardcoding UTC;
* a snapshot's `modified_at` is machine-local by definition, so it is stripped
  from the recorded payload and the epoch it was set to is recorded instead —
  the test asserts the string round-trips to that instant;
* `failures list` rows use a null `timestamp` (age `null`), because `age_hours`
  is measured from the wall clock at call time;
* a scenario may carry `env` (extra environment for both engines, with the
  `PROFILE` token replaced by the scratch profile), `mask` (payload paths whose
  value is the wall clock — `paused_at`, `checked_at`), `mask_findings` (a
  `kb doctor` finding whose answer depends on the interpreter's installed
  packages), `allow_nonzero` (a
  recorded failure is behaviour, not a capture bug) and `files` (relative paths
  whose content after the run is part of the expectation, which is how the
  config write path is held to the same bytes as the Python engine);
* `compare: "text"` records the exact stdout *and* stderr (the config-error path
  is Rich text on stdout plus a RichHandler block on stderr, even under
  `--json`), and `normalize_clock` replaces the two wall-clock values in it —
  the `config.yaml.corrupt_<epoch>` backup name and the `[MM/DD/YY HH:MM:SS]`
  log timestamp — so the row is reproducible;
* `expect_backup` records the `backups/` files a run left behind (name with the
  epoch normalised, content, mode), which is how the corrupt-config backup is
  held to the Python engine's copy;
* `COLUMNS` is pinned to 80 for every scenario: Rich wraps at the terminal width
  when one is attached, so an interactive capture would otherwise record a
  different fixture than CI.

`compare` decides what is asserted:

* `json` — the parsed payload (structural; for rows whose payload carries a
  wall clock or a machine-local mtime);
* `stdout` — the exact stdout bytes, profile path normalized. This is the mode
  every deterministic `--json` command uses: Python prints `json.dumps`
  defaults (`, ` / `: ` separators, insertion order), so a byte case is the only
  thing that catches a renderer regression;
* `digest` — an FNV-1a digest of the exact stdout, for payloads too large to
  check in (`providers`);
* `divergence` / `exit` — a recorded difference, or an exit code only.

The script refuses to write a fixture with no scenarios, and asserts the
recorded count, so an emptied fixture cannot silently turn the parity test into
a no-op.
"""
from __future__ import annotations

import base64
import json
import zipfile
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
FIXTURE = REPO / "crates/xpst-cli/tests/fixtures/local_surface.json"
SNAPSHOT_EPOCH = 1767225600  # 2026-01-01T00:00:00Z

#: The environment both engines are run under, whatever the caller inherited.
#: A scenario's `env` overrides any entry here (that is how a row proves a value
#: *does* matter); the fixture records this block and
#: `crates/xpst-cli/tests/local_surface.rs` replays exactly it, so a capture and
#: a replay can never disagree about the environment.
PINNED_ENV = {
    # `ScheduleManager._tz` is `local_zone()`, which reads TZ first, so an entry
    # with no `timezone` field renders in the machine zone.
    "TZ": "UTC",
    # rich's log stamp is `[%x %X]`; a locale that Python adopted would change
    # it, and stderr is part of a mismatch report.
    "LC_ALL": "C",
    "LANG": "C",
    # A payload that serialises a set would otherwise vary between runs.
    "PYTHONHASHSEED": "0",
}
#: The environment every scenario runs under, recorded in the fixture and
#: replayed by `crates/xpst-cli/tests/local_surface.rs`. A scenario's own `env`
#: block is applied last and overrides a pin — that is how a row proves a value
#: *does* matter.
#:
#: * ``TZ=UTC`` — ``ScheduleManager._tz`` is ``local_zone()``, which reads ``TZ``
#:   first, so an entry with a ``scheduled_time`` but no ``timezone`` field
#:   renders in the machine zone. Pinning makes that a property of the fixture.
#: * ``LC_ALL``/``LANG=C`` — the engine never calls ``locale.setlocale``, so
#:   this changes nothing today; pinned so a future one cannot make the fixture
#:   flaky.
#: * ``PYTHONHASHSEED=0`` — no scenario serialises a set today; pinned for the
#:   same reason.
#:
#: ``COLUMNS`` is deliberately NOT pinned here. Rich wraps at 80 columns when
#: stdout is not a TTY, and the Rust engine reproduces that wrap for the
#: messages that need it (`output::wrap_at`), so pinning a wider terminal
#: globally would make four existing rows disagree. A scenario whose output
#: carries a long path (`media fetch`'s progress lines) pins ``COLUMNS=200``
#: itself, which is the row proving the value matters.
PINNED_ENVIRONMENT = {
    "TZ": "UTC",
    "LC_ALL": "C",
    "LANG": "C",
    "PYTHONHASHSEED": "0",
}

# Stand-in media tools for the `readiness` rows. `readiness` only asks each one
# for its version, so a shell script with a fixed banner makes the ffmpeg/yt-dlp
# rows a property of the fixture instead of of the machine.
FFMPEG_STUB = (
    "#!/bin/sh\n"
    'echo "ffmpeg version 9.9.9-test Copyright (c) the xPST parity fixture"\n'
)
YTDLP_STUB = "#!/bin/sh\necho \"2026.01.01\"\n"

# `preflight` probes media through ffprobe. A stand-in that prints a fixed probe
# document makes every media row a property of the fixture instead of of the
# host's codecs; the numbers are chosen so the file is compliant everywhere
# (h264/yuv420p 1080x1920, 12.5 s, 2 Mbps, AAC 44.1 kHz).
#: A profile with every account disabled: `post --dry-run` resolves no
#: destination and refuses with the canonical NO_CONNECTED_ACCOUNTS error.
NOTHING_CONNECTED_CONFIG = (
    "version: 4\n"
    "accounts:\n"
    "  youtube:\n    enabled: false\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n"
)

#: One connected destination (X, cookie mode) so a media post resolves to a
#: single target and the ingest verdict is the document's subject.
POST_ONE_DESTINATION_CONFIG = (
    "version: 4\n"
    "accounts:\n"
    "  youtube:\n    enabled: false\n"
    "  x:\n    enabled: true\n    auth_mode: cookies\n"
    "    cookies_file: PROFILE/credentials/x_cookies.json\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n"
)

#: A profile with no connected account: `run`/`watch` refuse before the source
#: is asked, with the canonical `NO_CONNECTED_ACCOUNTS` error.
NO_DESTINATIONS_CONFIG = (
    "version: 4\n"
    "accounts:\n"
    "  youtube:\n    enabled: false\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n"
    "  threads:\n    enabled: false\n"
    "  facebook:\n    enabled: false\n"
    "  messenger:\n    enabled: false\n"
    "  local:\n    path: ''\n"
)

#: One connected destination (YouTube, no credential) and no source configured,
#: so a `run` reaches the source fetch and answers the shipped "not configured"
#: sentence without dialling.
RUN_ONE_DESTINATION_CONFIG = (
    "version: 4\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n"
)

#: Two connected destinations, for `backfill`'s missing-destination selection.
RUN_TWO_DESTINATIONS_CONFIG = (
    "version: 4\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: true\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n"
)

#: `failures retry`'s profile: the download directory is inside the scratch
#: profile so the shipped glob is a property of the fixture, not of the host.
RETRY_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: PROFILE/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n"
)

#: Three records: one with a YouTube failure and a local file, one with only an
#: X failure, one with a YouTube failure and no media file.
RETRY_STATE = json.dumps(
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

#: `backfill`'s state: a record missing X only, one missing both, one complete.
#: Store order is deliberate — the candidates must come back in it.
BACKFILL_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "tiktok:aaa": {
                "caption": "one",
                "posted_to": {"youtube": {"id": "y1"}},
            },
            "tiktok:bbb": {"caption": "two", "posted_to": {}},
            "tiktok:ccc": {
                "caption": "three",
                "posted_to": {"youtube": {"id": "y3"}, "x": {"id": "x3"}},
            },
        },
        "health": {"total_processed": 3, "platforms": {}},
    },
    indent=2,
)

#: `backfill --dry-run` with NO `--platforms`: the destination set is
#: `list(engine._platforms.keys())`, i.e. the engine's own insertion order. The
#: record is missing every connected destination, so `missing_platforms` IS the
#: destination set and the row byte-compares the order.
BACKFILL_DEFAULT_ORDER_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "tiktok:order": {"caption": "order", "posted_to": {}},
        },
        "health": {"total_processed": 1, "platforms": {}},
    },
    indent=2,
)

#: `backfill --dry-run`'s candidate rule, both halves: `tiktok:partial` is
#: missing X only (YouTube is recorded), `tiktok:complete` is posted to every
#: connected destination and must NOT be selected, and `tiktok:empty` carries an
#: EMPTY object for YouTube — present, so not missing (the shipped engine creates
#: the record for a failed attempt too).
BACKFILL_SELECTION_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "tiktok:partial": {
                "caption": "partial",
                "posted_to": {"youtube": {"id": "y1"}},
            },
            "tiktok:complete": {
                "caption": "complete",
                "posted_to": {"youtube": {"id": "y2"}, "x": {"id": "x2"}},
            },
            "tiktok:empty": {
                "caption": "empty",
                "posted_to": {"youtube": {}},
            },
        },
        "health": {"total_processed": 3, "platforms": {}},
    },
    indent=2,
)

#: `backfill`/`run` OUTSIDE the posting window with a PARTIALLY posted record:
#: `111` is already live on YouTube and still missing X. The shipped
#: `engine.backfill` → `post_manual(missing_platforms)` asks the anti-bot gate
#: per candidate with the record's OWN missing set, and `_process_video` settles
#: `state.is_video_posted` BEFORE the gate — so YouTube is `published` (an
#: `already_posted` no-op) and only X carries the gate's sentence. The Rust
#: engine asked the gate once with the REQUESTED set, which reported YouTube
#: FAILED for a post that was already live.
RUN_PARTIAL_STATE = {
    "version": 2,
    "posted_videos": {
        "111": {
            "source_url": "",
            "source_platform": "",
            "caption": "",
            "posted_to": {"youtube": {"id": "yt-1", "url": "https://youtu.be/yt-1"}},
            "downloaded_at": "2026-12-01T00:00:00.000000",
            "last_attempt": "2026-12-01T00:00:00.000000",
            "content_hash": None,
            "errors": {},
        }
    },
    "content_hashes": {},
    "health": {"total_processed": 1, "platforms": {}},
}

#: `backfill --platforms youtube,threads` where threads is NOT connected: the
#: shipped `post_manual` records a row per REQUESTED platform and asks whether an
#: uploader exists, so threads is `skipped_unconnected_result` (R3: a row, not a
#: silent drop) and the batch exits 0. The Rust engine dropped the row entirely
#: and exited 1.
BACKFILL_UNCONNECTED_STATE = {
    "version": 2,
    "posted_videos": {
        "111": {
            "source_url": "",
            "source_platform": "",
            "caption": "",
            "posted_to": {"youtube": {"id": "yt-1", "url": "https://youtu.be/yt-1"}},
            "downloaded_at": "2026-12-01T00:00:00.000000",
            "last_attempt": "2026-12-01T00:00:00.000000",
            "content_hash": None,
            "errors": {},
        }
    },
    "content_hashes": {},
    "health": {"total_processed": 1, "platforms": {}},
}

#: `get_due()`'s selection: a future entry, a completed one, an unparseable
#: stamp, and two due entries whose store order is the REVERSE of their
#: scheduled order. The two due ones must come back in store order.
SCHEDULE_DUE_ORDER = json.dumps(
    [
        {
            "id": "e-future",
            "scheduled_time": "2099-01-01T00:00:00+00:00",
            "status": "pending",
            "video_path": "/tmp/a.mp4",
            "caption": "future",
            "platforms": ["youtube"],
        },
        {
            "id": "e-due-2",
            "scheduled_time": "2020-01-02T00:00:00+00:00",
            "status": "pending",
            "video_path": "/tmp/b.mp4",
            "caption": "due2",
            "platforms": ["youtube"],
        },
        {
            "id": "e-done",
            "scheduled_time": "2020-01-01T00:00:00+00:00",
            "status": "completed",
            "video_path": "/tmp/c.mp4",
            "caption": "done",
            "platforms": ["youtube"],
        },
        {
            "id": "e-due-1",
            "scheduled_time": "2020-01-01T00:00:00+00:00",
            "status": "pending",
            "video_path": "/tmp/d.mp4",
            "caption": "due1",
            "platforms": ["youtube"],
        },
        {
            "id": "e-bad",
            "scheduled_time": "not-a-time",
            "status": "pending",
            "video_path": "/tmp/e.mp4",
            "caption": "bad",
            "platforms": ["youtube"],
        },
    ],
    indent=2,
)

FFPROBE_STUB = (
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

#: A scripted `yt-dlp`: `--dump-json` lists one entry, a download writes the
#: file `-o` names. The source half is a child process in both engines, so this
#: is what makes a `run` row reach the publish path with no network at all.
#: `YTDLP_ONE_ENTRY` is the listing; `YTDLP_FAILING` exits non-zero with no
#: stdout, which is the shipped `Failed to fetch videos: …` sentence.
YTDLP_ONE_ENTRY = (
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

YTDLP_FAILING = (
    "#!/bin/sh\n"
    'echo "ERROR: Unable to download webpage" >&2\n'
    "exit 1\n"
)

#: A `run` profile whose source is a scripted yt-dlp and whose one destination
#: (YouTube) has no credential: the candidate is fetched, downloaded and
#: attempted, and the uploader's own sentence is the document.
RUN_SCRIPTED_SOURCE_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: PROFILE/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    # TikTok is the SOURCE here, not a destination: the shipped engine
    # initialises a TikTok uploader whenever the account is enabled, and a
    # destination with no Content Posting API credentials fails its own row.
    "  tiktok:\n    enabled: false\n    username: someone\n"
)

#: The same profile with a state record already posted to YouTube under the
#: RAW source id — the key the shipped engine writes. `run --dry-run` must
#: select nothing.
RUN_ALREADY_POSTED_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "111": {
                "caption": "first clip",
                "posted_to": {"youtube": {"id": "yt-1", "url": "https://youtu.be/yt-1"}},
            }
        },
        "health": {"total_processed": 1, "platforms": {}},
    },
    indent=2,
)

#: `backfill --limit`'s state: the FIRST record is fully posted, the second is
#: missing X. The shipped dry run slices `[:limit]` before the missing test, so
#: `--limit 1` selects nothing and `--limit 2` selects the second record.
BACKFILL_LIMIT_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "tiktok:aaa": {
                "caption": "one",
                "posted_to": {"youtube": {"id": "y1"}, "x": {"id": "x1"}},
            },
            "tiktok:bbb": {
                "caption": "two",
                "posted_to": {"youtube": {"id": "y2"}},
            },
        },
        "health": {"total_processed": 2, "platforms": {}},
    },
    indent=2,
)

#: `run`/`watch`'s cycle stamp: a profile whose source answers one entry and
#: whose `state.json` already exists with `last_check: null`. The row records
#: `state.json` so the stamp is visible — a cycle that fetched and attempted a
#: candidate writes it, a cycle that fetched nothing leaves it null.
RUN_STAMP_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {},
        "health": {
            "total_processed": 0,
            "last_check": None,
            "last_wake_check": None,
            "platforms": {},
        },
    },
    indent=2,
)

#: The same profile with `last_wake_check` two hours before the pinned clock:
#: `Scheduler._needs_catch_up` compares against `check_interval * 2` (1800 s by
#: default), so a watch tick on this profile prints the shipped catch-up line
#: and fetches 20 instead of 5.
RUN_CATCHUP_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {},
        "health": {
            "total_processed": 0,
            "last_check": None,
            # Two hours before `BATCH_CLOCK` (16:00Z), NAIVE — the shipped
            # `get_last_wake_check` parses it naive and `_needs_catch_up`
            # compares it against the local wall clock, which the row pins.
            "last_wake_check": "2026-12-04T14:00:00.000000",
            "platforms": {},
        },
    },
    indent=2,
)

#: Two connected destinations AND a usable TikTok source: the shipped engine
#: initialises a TikTok source only when `accounts.tiktok.username` is set, so a
#: row that wants a fetched candidate must seed it (a config without it makes
#: Python record a source failure and return `no_new_videos`).
#: A run profile whose only connected destination cannot publish video: the
#: shipped `_content_refusal` refuses it before `upload_to_platform`, so the
#: anti-bot gate is never asked about it.
RUN_BLUESKY_ENABLED_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: PROFILE/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: false\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n    username: someone\n"
    "  bluesky:\n    enabled: true\n"
)

RUN_TWO_DESTINATIONS_SOURCE_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: PROFILE/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: true\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n    username: someone\n"
)

#: A run profile with a VIDEO destination (YouTube) beside a TEXT-ONLY one
#: (Bluesky). The shipped `check_and_post` iterates `engine._platforms` — every
#: initialised uploader — and `_process_video` has no `_content_refusal`, so
#: Bluesky reaches `upload_to_platform` and fails in the ENCODER
#: (`Encoding failed: Unknown platform: bluesky`). The Rust `run` used the video
#: route as its destination set, so Bluesky was missing from the document
#: entirely, and `filter_new` called a video that is live on YouTube and still
#: missing on Bluesky "fully posted" — `no_new_videos`/exit 0 where the shipped
#: engine reports a partial failure.
RUN_VIDEO_AND_TEXT_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: PROFILE/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n    username: someone\n"
    "  bluesky:\n    enabled: true\n"
)

#: A `state.json` in the SHIPPED `StateStore` shape (`json.dump` defaults, no
#: indent) with one record already posted to YouTube under the raw source id and
#: one destination (X) still missing. The shipped `_process_video` asks
#: `state.is_video_posted` BEFORE it builds an uploader, so the YouTube row is an
#: `already_posted` no-op (success, no provider call) and only X is attempted.
#: The Rust engine re-attempted YouTube — a failed row for a post that is already
#: live, and a different `state.json` — which no row could see because every
#: batch row seeded an EMPTY `posted_videos`.
RUN_ALREADY_POSTED_PARTIAL_STATE = {
    "version": 2,
    "posted_videos": {
        "111": {
            "source_url": "",
            "source_platform": "",
            "caption": "",
            "posted_to": {"youtube": {"id": "yt-1", "url": "https://youtu.be/yt-1"}},
            "downloaded_at": "2026-12-01T00:00:00.000000",
            "last_attempt": "2026-12-01T00:00:00.000000",
            "content_hash": None,
            "errors": {},
        }
    },
    "content_hashes": {},
    "health": {"total_processed": 1, "platforms": {}},
}

#: A record whose destination was written by an OLDER engine: the id sits under
#: the legacy `post_id` key and there is no `timestamp`. The shipped engine
#: mutates the raw dict, so the record keeps exactly those keys; a typed
#: `PostEntry` re-serialised it as `{"id": "", "url": …, "timestamp": "",
#: "post_id": …}` — a different document for the same fact.
RUN_LEGACY_RECORD_STATE = {
    "version": 2,
    "posted_videos": {
        "999": {
            "source_url": "",
            "source_platform": "",
            "caption": "old",
            "posted_to": {"youtube": {"post_id": "legacy-1", "url": "https://youtu.be/legacy-1"}},
            "downloaded_at": "2026-12-01T00:00:00.000000",
            "last_attempt": "2026-12-01T00:00:00.000000",
            "content_hash": None,
            "errors": {},
        }
    },
    "content_hashes": {},
    "health": {"total_processed": 1, "platforms": {}},
}

#: `schedule run`'s live path: one due entry whose media file exists and whose
#: destination has no credential. The entry must be CLAIMED (processing), fired
#: once, and marked `failed` with the uploader's own sentence — never left in
#: `processing` and never reported `nothing_due`.
SCHEDULE_DUE_LIVE = json.dumps(
    [
        {
            "id": "e-live",
            "scheduled_time": "2020-01-01T00:00:00+00:00",
            "status": "pending",
            "video_path": "PROFILE/downloads/clip1.mp4",
            "caption": "live",
            "platforms": ["youtube"],
        }
    ],
    indent=2,
)

#: `schedule run`'s TEXT route: X is the only enabled destination and there is
#: no cookie jar, so the entry fails with `_text_failure`'s sentence.
SCHEDULE_TEXT_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: PROFILE/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: false\n"
    "  x:\n    enabled: true\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n"
)

#: One due TEXT entry: no `video_path`, `content_type: text`, X as the target.
SCHEDULE_DUE_TEXT = json.dumps(
    [
        {
            "id": "e-text",
            "scheduled_time": "2020-01-01T00:00:00+00:00",
            "status": "pending",
            "video_path": "",
            "caption": "hello from the queue",
            "content_type": "text",
            "platforms": ["x"],
        }
    ],
    indent=2,
)

#: One due entry whose only destination cannot publish video: `_content_refusal`
#: settles it before `upload_to_platform`, so the entry is a FAILED attempt
#: (`UNSUPPORTED_FORMAT`) and `schedule run` exits 10.
SCHEDULE_DUE_BLUESKY = json.dumps(
    [
        {
            "id": "e-bsky",
            "scheduled_time": "2020-01-01T00:00:00+00:00",
            "status": "pending",
            "video_path": "PROFILE/downloads/clip1.mp4",
            "caption": "live",
            "platforms": ["bluesky"],
        }
    ],
    indent=2,
)

#: A profile whose only enabled destination is YouTube — a VIDEO-only
#: destination, so a TEXT or IMAGE entry is refused by `_content_refusal`.
SCHEDULE_YOUTUBE_ONLY_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: PROFILE/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n"
)

#: One due TEXT entry whose only destination cannot publish text. The shipped
#: `post_text` asks `_content_refusal(platform, "text")`, so the entry is a
#: FAILED attempt with the TEXT sentence and `schedule run` exits 10.
SCHEDULE_DUE_TEXT_TO_YOUTUBE = json.dumps(
    [
        {
            "id": "e-text-yt",
            "scheduled_time": "2020-01-01T00:00:00+00:00",
            "status": "pending",
            "video_path": "",
            "caption": "hello from the queue",
            "content_type": "text",
            "platforms": ["youtube"],
        }
    ],
    indent=2,
)

#: One due IMAGE entry whose only destination cannot publish images.
SCHEDULE_DUE_IMAGE_TO_YOUTUBE = json.dumps(
    [
        {
            "id": "e-img-yt",
            "scheduled_time": "2020-01-01T00:00:00+00:00",
            "status": "pending",
            "video_path": "PROFILE/downloads/pic.png",
            "caption": "a picture",
            "content_type": "image",
            "platforms": ["youtube"],
        }
    ],
    indent=2,
)

#: One due VIDEO entry whose only destination is requested but NOT connected.
#: The shipped `post_manual` records `skipped_unconnected_result` and never
#: reaches the anti-bot gate, so the entry is a FAILED fire (`all_success` is
#: false) while the batch still exits 0 — nothing was attempted, nothing failed.
SCHEDULE_DUE_UNCONNECTED = json.dumps(
    [
        {
            "id": "e-threads",
            "scheduled_time": "2020-01-01T00:00:00+00:00",
            "status": "pending",
            "video_path": "PROFILE/downloads/clip1.mp4",
            "caption": "live",
            "platforms": ["threads"],
        }
    ],
    indent=2,
)

#: `backfill`'s live path: one record missing YouTube, its file present, and a
#: destination with no credential. The shipped engine re-posts through
#: `post_manual`, so a NEW record keyed on the FILE appears and the original
#: record's `posted_to` is untouched.
BACKFILL_LIVE_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            # The record in the ENGINE's own shape (`_record_failure_inner` /
            # `_add_posted_video_inner` write all eight keys), so the row
            # compares the publish's effect rather than the seed's key set.
            "clip1": {
                "source_url": "",
                "source_platform": "tiktok",
                "caption": "one",
                "posted_to": {},
                "downloaded_at": "2026-12-01T00:00:00.000000",
                "last_attempt": "2026-12-01T00:00:00.000000",
                "content_hash": None,
            }
        },
        # All five keys, in the shipped `StateStore` order: the two engines
        # differ only in whether they MATERIALISE an absent key, so a seed that
        # carries them all makes the row compare the publish's effect.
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

#: `xpst_backfill {"source": ...}`: two records from different sources, both
#: missing YouTube. The tool's `source` argument must filter BEFORE the limit,
#: so a `tiktok` filter selects the tiktok record and never the youtube one.
BACKFILL_SOURCE_STATE = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "ytclip": {
                "caption": "yt",
                "source_platform": "youtube",
                "posted_to": {},
            },
            "ttclip": {
                "caption": "tt",
                "source_platform": "tiktok",
                "posted_to": {},
            },
        },
        "health": {"total_processed": 2, "platforms": {}},
    },
    indent=2,
)

#: The bidirectional cycle's profile: TikTok is the source (a scripted yt-dlp),
#: YouTube is the destination, and the state is empty. Inside the window the
#: cycle cross-posts `tiktok:111` to youtube; outside it nothing is fetched.
BIDIRECTIONAL_CONFIG = (
    "version: 4\n"
    "video:\n  download_dir: PROFILE/downloads\n"
    "accounts:\n"
    "  youtube:\n    enabled: true\n"
    "  x:\n    enabled: false\n"
    "  instagram:\n    enabled: false\n"
    "  tiktok:\n    enabled: false\n    username: someone\n"
)

#: A file the destinations would re-encode: HEVC/yuv444p 4K at 120 fps in Matroska.
FFPROBE_NONCOMPLIANT_STUB = (
    "#!/bin/sh\n"
    "cat <<'JSON'\n"
    '{"streams":[{"codec_type":"video","codec_name":"hevc","pix_fmt":"yuv444p",'
    '"width":3840,"height":2160,"avg_frame_rate":"120/1","r_frame_rate":"120/1",'
    '"bit_rate":"90000000","disposition":{"attached_pic":0}},'
    '{"codec_type":"audio","codec_name":"opus","sample_rate":"48000"}],'
    '"format":{"duration":"900.0","bit_rate":"90000000",'
    '"format_name":"matroska,webm"}}\n'
    "JSON\n"
)

# `verify-media` measures integrated loudness with an ffmpeg `loudnorm` pass and
# reads the filter's JSON block off stderr. A stand-in that prints a fixed block
# makes the `loudness` check a property of the fixture instead of of the host's
# codecs: -13.5 LUFS is 0.5 LU off YouTube's -14.0 target, so the check is `ok`
# and the detail carries the signed deviation.
FFMPEG_LOUDNESS_STUB = (
    "#!/bin/sh\n"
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
)

# A 1080x1920 PNG header: the still-image path reads the size from the file
# itself, so this row exercises the header reader rather than ffprobe.
PNG_HEADER_B64 = "iVBORw0KGgoAAAANSUhEUgAABDgAAAeA"

# `schedule install` shells out to `crontab`. A stand-in keeps its table in
# `$XPST_CRONTAB_STORE` (inside the scratch profile) and normalises the one
# machine-dependent token — the engine's own binary path — so the written
# crontab is a property of the fixture rather than of where the engine happens
# to be installed.
CRONTAB_STUB = (
    "#!/bin/sh\n"
    'store="${XPST_CRONTAB_STORE:-/nonexistent}"\n'
    'case "$1" in\n'
    '  -l) [ -f "$store" ] || { echo "no crontab for the fixture" >&2; exit 1; };'
    ' cat "$store" ;;\n'
    "  -) sed -E 's#^(\\*/[0-9]+ \\* \\* \\* \\* )[^ ]+( serve >> )#\\1<ENGINE>\\2#'"
    ' > "$store" ;;\n'
    '  -r) rm -f "$store" ;;\n'
    '  *) echo "unsupported: $*" >&2; exit 2 ;;\n'
    "esac\n"
)

# A plugin is Python code, so the Rust engine asks an interpreter for the
# inventory. The stand-in answers with the rows the shipped `PluginManager`
# produced for the seeded plugins (recorded into `bin/plugins.json`), and only
# when the engine asked about the profile's own plugin directory — a wrong
# resolution shows up as an empty list instead of a silent pass.
PLUGIN_PROBE_STUB = (
    "#!/bin/sh\n"
    'case "$3" in\n'
    '  */.xpst/plugins) cat "$(dirname "$0")/plugins.json" ;;\n'
    '  *) echo "unexpected plugin dir: $3" >&2; exit 1 ;;\n'
    "esac\n"
)

# One uploader with config options (a dict and a bare string, so both render
# branches are exercised), one source with no metadata, and one that raises at
# import time — the three shapes `PluginManager` has to survive.
PLUGIN_ALPHA = '''\
class AlphaUploader:
    pass


def register():
    return {
        "name": "alpha",
        "version": "1.2.0",
        "description": "Uploads to Alpha",
        "uploader": AlphaUploader,
        "config_options": [
            {"name": "api_key", "description": "the key", "default": "none"},
            "legacy_option",
        ],
    }
'''

PLUGIN_BETA = '''\
class BetaSource:
    pass


def register():
    return {"name": "beta", "source": BetaSource}
'''

PLUGIN_BROKEN = '''\
raise RuntimeError("this plugin does not import")
'''

#: 300 characters: past X's 280 ceiling, inside Instagram's 2200.
LONG_CAPTION = "a" * 300

RICH_STATE = {
    "version": 2,
    "posted_videos": {
        "v1": {
            "source_platform": "tiktok",
            "source_url": "https://example.invalid/v1",
            "posted_to": {
                "youtube": {"id": "a", "deleted": True},
                "x": {"id": "b"},
                "bluesky": {"id": "c"},
            },
            "errors": {"instagram": {"error": "boom", "timestamp": None, "count": 2}},
        },
        "v2": {"posted_to": {}, "errors": {}},
    },
    "health": {
        "total_processed": 5,
        "last_check": "2026-01-02T03:04:05",
        "last_wake_check": None,
        "platforms": {
            "youtube": {"status": "ok", "last_success": "2026-01-01T00:00:00", "failures": 0},
            "x": {"status": "error", "failures": 3},
        },
    },
}

STATE_DOC = json.dumps(
    {
        "version": 2,
        "posted_videos": {
            "v1": {
                "source_platform": "tiktok",
                "source_url": "https://example.invalid/v1",
                "posted_to": {"youtube": {"id": "a"}},
                "errors": {"instagram": {"error": "boom", "timestamp": None, "count": 2}},
            }
        },
        "health": {
            "total_processed": 1,
            "last_check": None,
            "last_wake_check": None,
            "platforms": {"youtube": {"status": "ok", "last_success": None, "failures": 0}},
        },
    },
    indent=2,
)

DEVICES_DOC = json.dumps(
    {
        "version": 1,
        "pairing_codes": [],
        "failed_attempts": [],
        "devices": [
            {
                "device_id": "dev-1",
                "label": "phone",
                "token_sha256": "abc",
                "created_at": 1767225600.0,
                "last_seen_at": 1767225600.0,
                "client": "",
                "revoked": False,
            }
        ],
    }
)

SCHEDULE_ENTRIES = [
    {
        "id": "id-late",
        "video_path": "/media/clip.mp4",
        "caption": "later",
        "scheduled_time": "2026-02-01T12:00:00+00:00",
        "timezone": "UTC",
        "platforms": ["youtube", "x"],
        "status": "pending",
    },
    {
        "id": "id-early",
        "video_path": "",
        "caption": "text post",
        "scheduled_time": "2026-01-15T09:30:00+00:00",
        "timezone": "America/New_York",
        "platforms": [],
        "status": "completed",
    },
    {"id": "id-bad", "caption": "no time", "status": "weird"},
    7,
]

#: An entry with a `scheduled_time` but **no** `timezone` field: the rendering
#: falls back to the machine zone, so it is the one shape that makes `TZ` matter.
ZONE_ENTRY = {
    "id": "id-zone",
    "video_path": "",
    "caption": "no timezone field",
    "scheduled_time": "2026-03-01T12:00:00+00:00",
    "platforms": [],
    "status": "pending",
}

#: A config with one secret-looking value, so `config export` masking is
#: exercised rather than assumed.
SECRET_CONFIG = """version: 4
accounts:
  youtube:
    enabled: true
    client_secret: super-secret-value
monitoring:
  log_level: INFO
"""

#: A valid knowledge store: three nuggets (one with an empty `source_url`, so the
#: citation falls back to the video id), two areas (one empty), a queue with a
#: failed item and a manifest with two sources.
KB_NUGGETS = (
    '{"n1": {"id": "n1", "point": "Intro to routing", "source_video_id": "vid-a", '
    '"timestamp_start": 0.0, "timestamp_end": 12.5, '
    '"source_url": "https://example.invalid/a", "difficulty": "beginner", "area_id": "a1"}, '
    '"n2": {"id": "n2", "point": "Advanced concurrency tuning", "source_video_id": "vid-a", '
    '"timestamp_start": 30.0, "timestamp_end": 45.0, "source_url": null, '
    '"difficulty": "advanced", "area_id": "a1"}, '
    '"n3": {"id": "n3", "point": "Loose note about caching", "source_video_id": "vid-b", '
    '"timestamp_start": 5.0, "timestamp_end": 9.0, "source_url": "", '
    '"difficulty": "intermediate", "area_id": null}}'
)

KB_AREAS = (
    '{"a1": {"id": "a1", "label": "Routing", "centroid": [], '
    '"nugget_ids": ["n1", "n2"], "order_index": 0}, '
    '"a2": {"id": "a2", "label": "Empty module", "centroid": [], '
    '"nugget_ids": [], "order_index": 1}}'
)

KB_QUEUE = (
    '{"schema_version": 1, "items": ['
    '{"id": "q1", "source": "https://example.invalid/one", "status": "failed", '
    '"reason": "transcript unavailable", "enqueued_at": 1.0, "seq": 1}, '
    '{"id": "q2", "source": "https://example.invalid/two", "status": "done", '
    '"enqueued_at": 2.0, "seq": 2}, '
    '{"id": "q3", "source": "https://example.invalid/three", "status": "pending", '
    '"enqueued_at": 3.0, "seq": 3}]}'
)

KB_MANIFEST = (
    '{"schema_version": 1, "sources": {'
    '"vid-a": {"source": "a", "embed_model": "m", "embed_dim": 3, "recorded_at": 0.0}, '
    '"vid-b": {"source": "b", "embed_model": "m", "embed_dim": 3, "recorded_at": 0.0}}, '
    '"aliases": {}}'
)

#: The `analytics.db` rows `best-time` is held to. `2026-01-01` is a Thursday
#: (weekday 3) and `2026-01-02` a Friday (4); the timestamps carry explicit
#: offsets so the wall-clock fields are machine-independent.
ANALYTICS_STATEMENTS = [
    "CREATE TABLE metric_snapshots ("
    "platform TEXT NOT NULL, post_id TEXT NOT NULL, captured_at TEXT NOT NULL, "
    "views INTEGER, likes INTEGER, comments INTEGER, shares INTEGER, "
    "reposts INTEGER, saves INTEGER, extra TEXT, "
    "collection_status TEXT, collection_error TEXT, "
    "PRIMARY KEY (platform, post_id, captured_at))",
    "INSERT INTO metric_snapshots (platform, post_id, captured_at, views, likes, "
    "comments, shares) VALUES ('youtube', 'p1', '2026-01-01T10:00:00+00:00', 1000, 40, 5, 2)",
    # Same (platform, captured_at) as p1: the first snapshot is the one that counts.
    "INSERT INTO metric_snapshots (platform, post_id, captured_at, views, likes, "
    "comments, shares) VALUES ('youtube', 'p1b', '2026-01-01T10:00:00+00:00', 1000, 40, 5, 2)",
    "INSERT INTO metric_snapshots (platform, post_id, captured_at, views, likes, "
    "comments, shares) VALUES ('youtube', 'p2', '2026-01-01T10:00:00+00:00', 500, 10, 1, 0)",
    "INSERT INTO metric_snapshots (platform, post_id, captured_at, views, likes, "
    "comments, shares) VALUES ('x', 'p3', '2026-01-02T11:30:00Z', 200, 30, 3, 1)",
    # Zero views: skipped, not a 0% bucket.
    "INSERT INTO metric_snapshots (platform, post_id, captured_at, views, likes, "
    "comments, shares) VALUES ('x', 'p4', '2026-01-02T11:30:00Z', 0, 0, 0, 0)",
    # A failed collection is not a measurement.
    "INSERT INTO metric_snapshots (platform, post_id, captured_at, views, likes, "
    "comments, shares, collection_status) VALUES "
    "('x', 'p5', '2026-01-03T09:00:00', 100, 5, 0, 0, 'failed')",
    "INSERT INTO metric_snapshots (platform, post_id, captured_at, views, likes, "
    "comments, shares) VALUES ('instagram', 'p6', '2026-01-04T18:00:00+00:00', 300, 12, 2, 1)",
    "INSERT INTO metric_snapshots (platform, post_id, captured_at, views, likes, "
    "comments, shares) VALUES ('instagram', 'p7', '2026-01-04T18:00:00+00:00', 300, 6, 1, 0)",
    # An unparseable timestamp is dropped.
    "INSERT INTO metric_snapshots (platform, post_id, captured_at, views, likes, "
    "comments, shares) VALUES ('tiktok', 'p8', 'not a timestamp', 100, 5, 0, 0)",
]

KB_STORE = {
    "config.yaml": "version: 4\n",
    "knowledge/default/nuggets.json": KB_NUGGETS,
    "knowledge/default/areas.json": KB_AREAS,
    "knowledge/default/queue.json": KB_QUEUE,
    "knowledge/default/manifest.json": KB_MANIFEST,
}


#: The setup transaction's wall-clock fields, masked at any depth. Shared by the
#: `wizard` and `setup` rows: both commands answer the same document.
WIZARD_MASK = [
    "transaction_id",
    "created_at",
    "updated_at",
    "started_at",
    "completed_at",
    "verified_at",
    "steps",
    "why",
]

#: The line prefixes of `setup_transaction.json` that carry the wall clock or a
#: fresh `uuid4`. `mask` blanks payload *keys* and does nothing to a written
#: file, so the persisted transaction is pinned with `mask_lines` instead: the
#: key survives and only its value is blanked, which keeps
#: `completion.state`/`completion.reason` byte-compared. `started_at`,
#: `completed_at` and `verified_at` are `null` on a fresh profile, so they are
#: deliberately not masked — a non-null value there is a real difference.
TRANSACTION_FILE_MASK_LINES = [
    '  "created_at": ',
    '  "transaction_id": ',
    '  "updated_at": ',
    '      "updated_at": ',
]

SCENARIOS = [
    {
        "name": "status_empty_profile",
        "argv": ["status", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        "name": "status_rich_state",
        "argv": ["status", "--json"],
        "seed": {"state.json": json.dumps(RICH_STATE, indent=2)},
        "compare": "stdout",
    },
    {
        "name": "status_corrupt_state",
        "argv": ["status", "--json"],
        "seed": {"state.json": "{not json"},
        "compare": "stdout",
    },
    {
        "name": "status_legacy_v1",
        "argv": ["status", "--json"],
        "seed": {
            "state.json": json.dumps(
                {
                    "posted_videos": {"old": {"posted_to": {"youtube": {"id": "x"}}}},
                    "health": {
                        "total_processed": 1,
                        "platforms": {"youtube": {"status": "ok", "failures": 0}},
                    },
                }
            )
        },
        "compare": "stdout",
    },
    {
        # Python raises KeyError('platforms') and exits 1 on this shape; the
        # Rust reader fills the default platform table and reports it. Recorded
        # as a named divergence rather than quietly differing.
        "name": "status_health_without_platforms",
        "argv": ["status", "--json"],
        "seed": {
            "state.json": json.dumps(
                {"version": 2, "posted_videos": {}, "health": {"total_processed": 3}}
            )
        },
        "compare": "divergence",
        "rust_exit_code": 0,
        "why": (
            "Python's get_statistics() indexes health['platforms'] directly and raises "
            "KeyError (exit 1, traceback, no JSON). The Rust reader fills the same "
            "default platform table the loader creates for a missing health block, so "
            "status answers instead of crashing."
        ),
    },
    {
        "name": "status_legacy_cross_posted",
        "argv": ["status", "--json"],
        "seed": {
            "state.json": json.dumps(
                {
                    "cross_posted": {
                        "tiktok:abc": {"youtube": {"post_id": "p1", "url": "u", "timestamp": "t"}}
                    }
                }
            )
        },
        "compare": "stdout",
    },
    {
        "name": "status_backup_recovery",
        "argv": ["status", "--json"],
        "seed": {
            "state.json": "[]",
            "backups/state_0000000000000000100.json": json.dumps(
                {"version": 2, "posted_videos": {"b": {"posted_to": {"x": {"id": "1"}}}}}
            ),
        },
        "compare": "stdout",
    },
    {
        "name": "failures_list_rich",
        "argv": ["failures", "list", "--json"],
        "seed": {"state.json": json.dumps(RICH_STATE, indent=2)},
        "compare": "stdout",
    },
    {
        "name": "failures_list_empty",
        "argv": ["failures", "list", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        "name": "schedule_list_missing_store",
        "argv": ["schedule", "list", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        "name": "schedule_list_empty_store",
        "argv": ["schedule", "list", "--json"],
        "seed": {"schedule.json": "[]"},
        "compare": "stdout",
    },
    {
        "name": "schedule_list_entries",
        "argv": ["schedule", "list", "--json"],
        "seed": {"schedule.json": json.dumps(SCHEDULE_ENTRIES)},
        "compare": "stdout",
    },
    {
        "name": "schedule_list_paused",
        "argv": ["schedule", "list", "--json"],
        "seed": {
            "schedule.json": json.dumps(SCHEDULE_ENTRIES[:2]),
            "schedule.paused.json": json.dumps(
                {"paused_at": "2026-01-01T00:00:00+00:00", "reason": "operator pause"}
            ),
        },
        "compare": "stdout",
    },
    {
        "name": "schedule_list_snapshots",
        "argv": ["schedule", "list", "--json"],
        "seed": {
            "schedule.json": "[]",
            "schedule.json.paused-20260101-000000": json.dumps([{"id": "s1"}, {"id": "s2"}]),
        },
        "snapshot_epoch": SNAPSHOT_EPOCH,
        "compare": "json",
    },
    {
        "name": "schedule_list_non_array",
        "argv": ["schedule", "list", "--json"],
        "seed": {"schedule.json": "{}"},
        "compare": "stdout",
    },
    {
        "name": "schedule_list_unreadable_pause",
        "argv": ["schedule", "list", "--json"],
        "seed": {"schedule.paused.json": "[1,2,3]"},
        "compare": "stdout",
    },
    {
        "name": "status_explicit_config_missing",
        # `--config` is a root option in both engines: it must precede the
        # subcommand, or Click rejects it as an unknown option.
        "argv": ["--config", "MISSING", "status", "--json"],
        "seed": {},
        "compare": "exit",
    },
    {
        # The state directory is the config file's parent, so an explicit
        # --config must read state from beside that file, not from the profile.
        "name": "status_reads_state_from_the_config_directory",
        "argv": ["--config", "ALT", "status", "--json"],
        "substitutions": {"ALT": "alt/config.yaml"},
        "seed": {
            "alt/config.yaml": "version: 4\n",
            "alt/state.json": json.dumps(
                {
                    "version": 2,
                    "posted_videos": {"z": {"posted_to": {"threads": {"id": "t"}}}},
                }
            ),
            "state.json": json.dumps(
                {"version": 2, "posted_videos": {"ignored": {"posted_to": {}}}}
            ),
        },
        "compare": "stdout",
    },
    # ── the local write surface (t_8e065790) ──────────────────────────────
    {
        "name": "config_export_masked",
        "config_dir": ".xpst",
        "argv": ["config", "export", "PROFILE/.xpst/out.yaml", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG},
        "files": [".xpst/out.yaml"],
        "compare": "json",
    },
    {
        "name": "config_export_raw",
        "config_dir": ".xpst",
        "argv": ["config", "export", "PROFILE/.xpst/raw.yaml", "--raw", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG},
        "files": [".xpst/raw.yaml"],
        "compare": "json",
    },
    {
        "name": "config_export_missing_source",
        "config_dir": ".xpst",
        "argv": ["config", "export", "PROFILE/.xpst/out.yaml", "--file", "MISSING", "--json"],
        "seed": {},
        "allow_nonzero": True,
        "compare": "json",
    },
    # `config show` resolves `~/.xpst/config.yaml` from HOME in the Python engine
    # (it ignores XPST_CONFIG_DIR), so the profile is pinned to `<profile>/.xpst`
    # and both engines read the same file. These are byte cases: the payload is
    # the raw YAML document, so key order and separators are the whole contract.
    {
        "name": "config_show_masked",
        "config_dir": ".xpst",
        "argv": ["config", "show", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG},
        "compare": "stdout",
    },
    {
        "name": "config_show_raw",
        "config_dir": ".xpst",
        "argv": ["config", "show", "--raw", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG},
        "compare": "stdout",
    },
    {
        "name": "config_show_missing",
        "config_dir": ".xpst",
        "argv": ["config", "show", "--file", "MISSING", "--json"],
        "seed": {},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        "name": "config_set_bool",
        "config_dir": ".xpst",
        "argv": ["config", "set", "accounts.youtube.enabled", "false", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG},
        "files": [".xpst/config.yaml"],
        "compare": "json",
    },
    {
        "name": "config_set_int",
        "config_dir": ".xpst",
        "argv": ["config", "set", "rate_limits.youtube", "10", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG},
        "files": [".xpst/config.yaml"],
        "compare": "json",
    },
    {
        "name": "config_set_float_new_section",
        "config_dir": ".xpst",
        "argv": ["config", "set", "anti_bot.min_delay", "1.5", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG},
        "files": [".xpst/config.yaml"],
        "compare": "json",
    },
    {
        "name": "config_set_string",
        "config_dir": ".xpst",
        "argv": ["config", "set", "monitoring.log_level", "DEBUG", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG},
        "files": [".xpst/config.yaml"],
        "compare": "json",
    },
    {
        "name": "config_import_merge",
        "config_dir": ".xpst",
        "argv": ["config", "import", "PROFILE/in.yaml", "--json"],
        "seed": {
            ".xpst/config.yaml": SECRET_CONFIG,
            "in.yaml": "rate_limits:\n  youtube: 12\nnew_section:\n  a: 1\n",
        },
        "files": [".xpst/config.yaml"],
        "compare": "json",
    },
    {
        "name": "config_import_replace",
        "config_dir": ".xpst",
        "argv": ["config", "import", "PROFILE/in.yaml", "--replace", "--json"],
        "seed": {
            ".xpst/config.yaml": SECRET_CONFIG,
            "in.yaml": "version: 4\nmonitoring:\n  log_level: WARNING\n",
        },
        "files": [".xpst/config.yaml"],
        "compare": "json",
    },
    {
        "name": "config_import_no_changes",
        "config_dir": ".xpst",
        "argv": ["config", "import", "PROFILE/in.yaml", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG, "in.yaml": SECRET_CONFIG},
        "compare": "json",
    },
    {
        "name": "config_import_invalid_structure",
        "config_dir": ".xpst",
        "argv": ["config", "import", "PROFILE/in.yaml", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG, "in.yaml": "rate_limits: 5\n"},
        "allow_nonzero": True,
        "compare": "json",
    },
    {
        "name": "config_import_strict_warning",
        "config_dir": ".xpst",
        "argv": ["config", "import", "PROFILE/in.yaml", "--strict", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG, "in.yaml": "unknown_key: 1\n"},
        "allow_nonzero": True,
        "compare": "json",
    },
    {
        "name": "config_fix_clean",
        "config_dir": ".xpst",
        "argv": ["config", "fix", "--json"],
        "seed": {".xpst/config.yaml": SECRET_CONFIG},
        "env": {"HOME": "PROFILE"},
        "compare": "json",
    },
    {
        "name": "config_fix_stale_path",
        "config_dir": ".xpst",
        "argv": ["config", "fix", "--json"],
        "seed": {
            ".xpst/config.yaml": "version: 4\nvideo:\n  download_dir: ~/.crosspstr/downloads\n"
        },
        "compare": "json",
    },
    {
        "name": "byo_status_no_app",
        "argv": ["byo", "status", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "compare": "json",
    },
    {
        "name": "byo_status_config_app_id",
        "argv": ["byo", "status", "--json"],
        "seed": {
            "config.yaml": "version: 4\naccounts:\n  instagram:\n    app_id: '1234567890123456'\n"
        },
        "compare": "json",
    },
    {
        "name": "byo_status_config_pair",
        "argv": ["byo", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  instagram:\n    app_id: '1234567890123456'\n"
                "    app_secret: 'synthetic-secret-0123456789'\n"
            )
        },
        "compare": "json",
    },
    {
        # The encrypted store is the FIRST credential source, so this row pins
        # `store_id_key`/`store_secret_key` in the captured registry: a wrong key
        # reads as "no app configured" forever and nothing else would notice.
        "name": "byo_status_stored_app",
        "argv": ["byo", "status", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "credential": {
            "byo_meta_app_id": "1234567890123456",
            "byo_meta_app_secret": "synthetic-secret-0123456789",
        },
        "compare": "json",
    },
    {
        "name": "byo_clear_unknown_platform",
        "argv": ["byo", "clear", "nope", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "allow_nonzero": True,
        # The error path is `console.print`, i.e. text on stdout even under
        # `--json`, so the expectation is the exact text.
        "compare": "stdout",
    },
    {
        "name": "capabilities",
        "argv": ["capabilities", "--json"],
        "seed": {},
        "compare": "json",
    },
    {
        "name": "chat_platforms_no_channels",
        "argv": ["chat", "platforms", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "mask": ["checked_at"],
        "compare": "json",
    },
    {
        "name": "chat_platforms_channels",
        "argv": ["chat", "platforms", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\nchat:\n  twitch_channels:\n  - somechannel\n"
                "  kick_channels:\n  - somekick\n  youtube_video_id: abc123\n"
            )
        },
        "mask": ["checked_at"],
        "compare": "json",
    },
    {
        "name": "media_status_env_override",
        "argv": ["media", "status", "--json"],
        "seed": {"bin/ffmpeg": "#!/bin/sh\n", "bin/ffprobe": "#!/bin/sh\n"},
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
        },
        "compare": "json",
    },
    {
        "name": "schedule_pause",
        "argv": ["schedule", "pause", "--reason", "operator pause", "--json"],
        "seed": {},
        "mask": ["paused_at"],
        # The marker's bytes are pinned by `xpst-state`'s own unit test; here
        # the payload is the expectation, because the marker carries the wall
        # clock and two runs never agree on it.
        "compare": "json",
    },
    {
        "name": "schedule_pause_already_paused",
        "argv": ["schedule", "pause", "--reason", "again", "--json"],
        "seed": {
            "schedule.paused.json": json.dumps(
                {"paused_at": "2026-01-01T00:00:00+00:00", "reason": "operator pause"}
            )
        },
        "compare": "stdout",
    },
    {
        "name": "schedule_resume",
        "argv": ["schedule", "resume", "--json"],
        "seed": {
            "schedule.paused.json": json.dumps(
                {"paused_at": "2026-01-01T00:00:00+00:00", "reason": "operator pause"}
            )
        },
        "compare": "stdout",
    },
    {
        "name": "schedule_resume_not_paused",
        "argv": ["schedule", "resume", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        "name": "schedule_list_ignores_root_config",
        "argv": ["--config", "MISSING", "schedule", "list", "--json"],
        "seed": {"schedule.json": json.dumps(SCHEDULE_ENTRIES[:1])},
        "compare": "stdout",
    },
    # ── the provider surface (t_53b960e8) ─────────────────────────────────
    #
    # `providers` prints ~54 kB, so the fixture records a digest of the exact
    # stdout plus a summary instead of the whole document: any byte change
    # fails the test, and `--check-with` prints the real diff in CI. The
    # summary is what a reader needs to see what the row covers.
    {
        "name": "providers_pristine",
        "argv": ["providers", "--json"],
        "seed": {},
        "compare": "digest",
    },
    {
        "name": "providers_community_mode",
        "argv": ["providers", "--json"],
        "seed": {"config.yaml": "version: 4\nprovider_mode: community\n"},
        "compare": "digest",
    },
    {
        "name": "providers_x_api_v2",
        "argv": ["providers", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  x:\n    auth_mode: api_v2\n"
                "    bearer_token: synthetic-bearer-token\n"
            )
        },
        "compare": "digest",
    },
    {
        "name": "providers_instagram_session",
        "argv": ["providers", "--json"],
        "seed": {"config.yaml": "version: 4\naccounts:\n  instagram:\n    auth_mode: session\n"},
        "compare": "digest",
    },
    {
        "name": "providers_tiktok_zernio",
        "argv": ["providers", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  tiktok:\n    provider: zernio\n"
                "    aggregator:\n      account_id: 'acct-1'\n"
            )
        },
        "compare": "digest",
    },
    {
        "name": "providers_tiktok_browser",
        "argv": ["providers", "--json"],
        "seed": {"config.yaml": "version: 4\naccounts:\n  tiktok:\n    publish_mode: browser\n"},
        "compare": "digest",
    },
    {
        "name": "providers_youtube_shorts",
        "argv": ["providers", "--json"],
        "seed": {"config.yaml": "version: 4\naccounts:\n  youtube:\n    video_mode: shorts\n"},
        "compare": "digest",
    },
    {
        "name": "providers_rumble_key",
        "argv": ["providers", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  rumble:\n    enabled: true\n"
                "    api_key: synthetic-rumble-key\n"
            )
        },
        "compare": "digest",
    },
    {
        "name": "providers_disabled_accounts",
        "argv": ["providers", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  youtube:\n    enabled: false\n"
                "  x:\n    enabled: false\n"
            )
        },
        "compare": "digest",
    },
    {
        "name": "providers_x_duration_cap",
        # The account's verified ceiling replaces the destination manifest's
        # default; the *source* manifest must not gain the key.
        "argv": ["providers", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  x:\n    max_video_duration_seconds: 300\n"
            )
        },
        "compare": "digest",
    },
    {
        "name": "providers_env_override",
        "argv": ["providers", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "env": {"XPST_X_AUTH_MODE": "api_v2", "XPST_PROVIDER_MODE": "community"},
        "compare": "digest",
    },
    {
        "name": "providers_legacy_crosspstr_path",
        # `_fix_legacy_paths` rewrites `.crosspstr` → `.xpst` before the rebase,
        # so the shipped path resolves inside the profile and the credential
        # file beside it is found.
        "argv": ["providers", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  x:\n"
                "    cookies_file: ~/.crosspstr/credentials/x_cookies.json\n"
            ),
            "credentials/x_cookies.json": "synthetic\n",
        },
        "env": {"HOME": "PROFILE"},
        "compare": "digest",
    },
    {
        "name": "providers_config_flag_rebases_onto_the_config_directory",
        # `--config` and `XPST_CONFIG_DIR` name different directories: the
        # rebase root is the config file's parent, not the env value.
        "argv": ["--config", "ALT", "providers", "--json"],
        "substitutions": {"ALT": "alt/config.yaml"},
        "seed": {
            "alt/config.yaml": "version: 4\n",
            "alt/credentials/x_cookies.json": "synthetic\n",
        },
        "env": {"HOME": "PROFILE"},
        "compare": "digest",
    },
    {
        "name": "providers_config_set_numeric_modes",
        # `xpst config set provider_mode 5` and `... accounts.x.auth_mode 2`
        # write unquoted numbers. Python's `_merge_config` stores
        # `str(provider_mode)` and `_auth_mode()` stores `str(auth_mode)`, so the
        # payload carries "5"/"2" rather than the enum defaults.
        "argv": ["providers", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\nprovider_mode: 5\naccounts:\n  x:\n"
                "    auth_mode: 2\n    enabled: true\n"
            )
        },
        "compare": "digest",
    },
    {
        "name": "messenger_status_config_set_numeric_page_id",
        # `xpst config set accounts.messenger.page_id 1234567890` writes an int.
        # Python's payload is `page_id or None` (raw), so the page reports
        # configured; `webhook_path` and the `comment_platforms` elements are
        # emitted verbatim too.
        "argv": ["messenger", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  messenger:\n    enabled: true\n"
                "    page_id: 1234567890\n    webhook_path: 12345\n"
                "    comment_platforms: [instagram, 2]\n"
            )
        },
        "compare": "json",
    },
    {
        "name": "messenger_status_env_reply_rules",
        "argv": ["messenger", "status", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "env": {"XPST_MESSENGER_REPLY_RULES": '{"hi": "hello", "*": "yo"}'},
        "compare": "json",
    },
    {
        "name": "messenger_status_env_comment_platforms",
        "argv": ["messenger", "status", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "env": {"XPST_MESSENGER_COMMENT_PLATFORMS": "instagram"},
        "compare": "json",
    },
    {
        "name": "messenger_status_unconfigured",
        "argv": ["messenger", "status", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "compare": "json",
    },
    {
        "name": "messenger_status_configured",
        "argv": ["messenger", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  messenger:\n    enabled: true\n"
                "    page_id: '1234567890'\n"
                "    page_access_token: synthetic-page-token-0123456789\n"
                "    auto_reply: true\n    comment_reply_enabled: true\n"
                "    comment_platforms:\n    - instagram\n"
                "    reply_rules:\n      hi: hello\n"
            )
        },
        "compare": "json",
    },
    {
        "name": "messenger_status_short_token",
        "argv": ["messenger", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\naccounts:\n  messenger:\n    page_id: '1'\n"
                "    page_access_token: short\n"
            )
        },
        "compare": "json",
    },
    # ── the environment the harness pins (t_d919ab2e) ─────────────────────
    {
        # No `timezone` field, no per-scenario override: the rendering is the
        # pinned `TZ=UTC`. Delete the pin and this row renders in the machine
        # zone instead, which is exactly the failure the pin exists to prevent.
        "name": "schedule_list_pinned_zone",
        "argv": ["schedule", "list", "--json"],
        "seed": {"schedule.json": json.dumps([ZONE_ENTRY])},
        "compare": "json",
    },
    {
        # The same entry under a zone 14 hours ahead: both engines must follow
        # `TZ` rather than hardcoding UTC, so the pin above cannot be hiding a
        # machine-zone path that only one engine implements.
        "name": "schedule_list_machine_zone",
        "argv": ["schedule", "list", "--json"],
        "seed": {"schedule.json": json.dumps([ZONE_ENTRY])},
        "env": {"TZ": "Pacific/Kiritimati"},
        "compare": "json",
    },
    # ── the config-load error path (t_5cb9e1e9) ───────────────────────────
    #
    # `XPSTConfig.load` copies a corrupt config to `backups/`, prints a
    # Rich-wrapped `Configuration error:` line on **stdout** and logs the copy
    # through a `RichHandler` on **stderr** — even under `--json`, because the
    # print happens before any JSON exists. The loader is shared, so the same
    # two shapes are pinned on every command that reports them: an empty file
    # (backed up) and a document that parses but is not a mapping (not backed
    # up, because nothing was lost).
    #
    # The config is named by a *relative* `--config` and the run happens from
    # the scratch profile, so the message carries `cfg/config.yaml` rather than
    # an absolute path. That is what makes the row byte-comparable: Rich wraps
    # at 80 columns, so an absolute path of a different length would move every
    # fold. Only the wall clock is normalised.
    {
        "name": "config_load_empty_file_byo_status",
        "argv": ["--config", "cfg/config.yaml", "byo", "status", "--json"],
        "seed": {"cfg/config.yaml": ""},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "normalize_clock": True,
        "expect_backup": True,
        "compare": "text",
    },
    {
        "name": "config_load_empty_file_providers",
        "argv": ["--config", "cfg/config.yaml", "providers", "--json"],
        "seed": {"cfg/config.yaml": ""},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "normalize_clock": True,
        "expect_backup": True,
        "compare": "text",
    },
    {
        "name": "config_load_empty_file_messenger_status",
        "argv": ["--config", "cfg/config.yaml", "messenger", "status", "--json"],
        "seed": {"cfg/config.yaml": ""},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "normalize_clock": True,
        "expect_backup": True,
        "compare": "text",
    },
    {
        "name": "config_load_empty_file_status",
        "argv": ["--config", "cfg/config.yaml", "status", "--json"],
        "seed": {"cfg/config.yaml": ""},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "normalize_clock": True,
        "expect_backup": True,
        "compare": "text",
    },
    # `pathlib.Path(config_path)` normalises before the message, the backup
    # directory and the existence check: `./cfg/config.yaml` (what shell
    # completion hands you) prints `cfg/config.yaml`, and a trailing slash
    # still reads the file instead of taking the "explicit path missing"
    # branch (`Path::new("cfg/config.yaml/").exists()` is false on Linux).
    {
        "name": "config_load_dot_prefix_byo_status",
        "argv": ["--config", "./cfg/config.yaml", "byo", "status", "--json"],
        "seed": {"cfg/config.yaml": ""},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "normalize_clock": True,
        "expect_backup": True,
        "compare": "text",
    },
    {
        "name": "config_load_trailing_slash_byo_status",
        "argv": ["--config", "cfg/config.yaml/", "byo", "status", "--json"],
        "seed": {"cfg/config.yaml": ""},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "normalize_clock": True,
        "expect_backup": True,
        "compare": "text",
    },
    {
        "name": "config_load_non_mapping_byo_status",
        "argv": ["--config", "cfg/config.yaml", "byo", "status", "--json"],
        "seed": {"cfg/config.yaml": "- 1\\n"},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "compare": "text",
    },
    {
        "name": "config_load_non_mapping_providers",
        "argv": ["--config", "cfg/config.yaml", "providers", "--json"],
        "seed": {"cfg/config.yaml": "- 1\\n"},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "compare": "text",
    },
    {
        "name": "config_load_non_mapping_messenger_status",
        "argv": ["--config", "cfg/config.yaml", "messenger", "status", "--json"],
        "seed": {"cfg/config.yaml": "- 1\\n"},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "compare": "text",
    },
    {
        "name": "config_load_non_mapping_status",
        "argv": ["--config", "cfg/config.yaml", "status", "--json"],
        "seed": {"cfg/config.yaml": "- 1\\n"},
        "cwd": "PROFILE",
        "backup_dir": "cfg/backups",
        "allow_nonzero": True,
        "compare": "text",
    },
    # ── the state / quota / logs / devices / stream / bio / audit tranche ──
    {
        "name": "state_export_ok",
        "argv": ["state", "export", "PROFILE/out.json", "--json"],
        "seed": {"config.yaml": "version: 4\n", "state.json": STATE_DOC},
        "files": ["out.json"],
        "compare": "json",
    },
    {
        "name": "state_export_missing",
        "argv": ["state", "export", "PROFILE/out.json", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "allow_nonzero": True,
        "compare": "json",
    },
    {
        "name": "state_import_yes",
        "argv": ["state", "import", "PROFILE/incoming.json", "--yes", "--json"],
        "seed": {
            "config.yaml": "version: 4\n",
            "state.json": STATE_DOC,
            "incoming.json": '{"version": 2, "posted_videos": {"z": {"posted_to": {}}}}',
        },
        "files": ["state.json"],
        "compare": "json",
    },
    {
        "name": "state_backup_ok",
        "argv": ["state", "backup", "--json"],
        "seed": {"config.yaml": "version: 4\n", "state.json": STATE_DOC},
        "mask": ["backup"],
        "compare": "json",
    },
    {
        "name": "failures_clear_all",
        "argv": ["failures", "clear", "--json"],
        "seed": {"config.yaml": "version: 4\n", "state.json": STATE_DOC},
        "files": ["state.json"],
        "compare": "json",
    },
    {
        "name": "failures_clear_one",
        "argv": ["failures", "clear", "v1", "--json"],
        "seed": {"config.yaml": "version: 4\n", "state.json": STATE_DOC},
        "files": ["state.json"],
        "compare": "json",
    },
    {
        "name": "quota_defaults",
        "argv": ["quota", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "compare": "json",
    },
    {
        "name": "logs_present",
        "argv": ["logs", "--json"],
        "seed": {
            "config.yaml": "version: 4\nmonitoring:\n  log_file: ~/xpst.log\n",
            "xpst.log": "line one\nline two\n",
        },
        "compare": "json",
    },
    {
        "name": "devices_list",
        "argv": ["devices", "--json"],
        "seed": {"config.yaml": "version: 4\n", "devices.json": DEVICES_DOC},
        "compare": "json",
    },
    {
        "name": "pair_fixed_code",
        "argv": ["pair", "--code", "ABCD2345", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "mask": ["created_at", "expires_at"],
        "compare": "json",
    },
    {
        "name": "stream_destinations",
        "argv": ["stream", "destinations", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "compare": "json",
    },
    {
        "name": "stream_set_key_ok",
        "argv": [
            "stream", "set-key", "youtube",
            "--ingest-url", "rtmps://a.example/live2", "--key", "secret123", "--json",
        ],
        "seed": {"config.yaml": "version: 4\n"},
        "compare": "json",
    },
    {
        "name": "stream_clear_key",
        "argv": ["stream", "clear-key", "youtube", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "compare": "json",
    },
    {
        "name": "stream_relay_config_output",
        "argv": ["stream", "relay-config", "--output", "PROFILE/mediamtx.yml", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "credential_json": {
            "stream_destination_youtube": {
                "ingest_url": "rtmps://a.example/live2",
                "stream_key": "secret123",
            }
        },
        "files": ["mediamtx.yml"],
        "compare": "json",
    },
    {
        # No destination is stored, so the command prints the JSON error AND the
        # wrapped text line (Python does both); compare the whole stdout.
        "name": "stream_relay_config_empty",
        "argv": ["stream", "relay-config", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        "name": "bio_masked",
        "argv": ["bio", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "credential": {"dashboard_api_token": "SYNTHETIC_dashboard_api_token_0001"},
        "compare": "json",
    },
    {
        "name": "bio_reveal",
        "argv": ["bio", "--reveal", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "credential": {"dashboard_api_token": "SYNTHETIC_dashboard_api_token_0001"},
        "compare": "json",
    },
    {
        "name": "security_audit",
        "argv": ["security-audit", "--json"],
        # `ffmpeg_available` is a property of the machine: the check is
        # `resolve_ffmpeg_path() is not None`, so a runner without ffmpeg
        # reports "FFmpeg not found" and flips `overall_status` to fail. Pin a
        # stub through `XPST_FFMPEG_PATH` the way the readiness rows do, so the
        # captured payload is the fixture's and not the host's.
        "seed": {
            "config.yaml": "version: 4\n",
            "bin/ffmpeg": "#!/bin/sh\necho \"ffmpeg version 9.9.9-test\"\n",
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "compare": "json",
    },
    {
        "name": "mcp_list",
        "argv": ["mcp", "list", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "compare": "json",
    },
    {
        "name": "app_missing",
        "argv": ["app"],
        "seed": {"config.yaml": "version: 4\n"},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    # The knowledge workspace resolves from XPST_HOME (default `~/.xpst`), not
    # from XPST_CONFIG_DIR, so every kb scenario pins XPST_HOME to the profile
    # and seeds `<profile>/knowledge/<name>/...`. (The first version of these
    # rows seeded `.xpst/knowledge/...` while pinning XPST_HOME to the profile,
    # so neither engine ever read the file and "populated" asserted an empty
    # store — a vacuous row. The seeds below are the real thing.)
    {
        "name": "kb_areas_empty",
        "argv": ["kb", "areas", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "kb_areas_populated",
        "argv": ["kb", "areas", "--json"],
        "seed": {"config.yaml": "version: 4\n", "knowledge/default/areas.json": KB_AREAS},
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        # `Area.from_dict` splats the mapping into the dataclass, so a record
        # with no `id` is a TypeError: Python quarantines the file and reports
        # an empty store. The renamed file is part of the expectation.
        "name": "kb_areas_quarantined_missing_id",
        "argv": ["kb", "areas", "--json"],
        "seed": {
            "config.yaml": "version: 4\n",
            "knowledge/default/areas.json": (
                '{"a": {"label": "Alpha", "order_index": 0, "nugget_ids": ["n1"]}}'
            ),
        },
        "env": {"XPST_HOME": "PROFILE"},
        "files": ["knowledge/default/areas.json.corrupt"],
        "compare": "json",
    },
    # ── the live health report (t_25b95efc) ───────────────────────────────
    #
    # `doctor --json` is the live report: probes, canonical status, badges,
    # quota, cooldowns and the environment. On a seeded no-credential profile
    # every probe short-circuits before a socket opens, so the payload is
    # deterministic apart from the wall clock (`checked_at`, `checked_at_iso`,
    # `check_age_seconds`) and the connectivity detail. The probe is pointed at
    # a loopback listener so the ANSWER is deterministic too (an offline runner
    # would otherwise add a network issue and change `all_clear`), and the
    # detail — which carries a measured latency — is masked.
    {
        "name": "doctor_no_credentials",
        "argv": ["doctor", "--json"],
        "seed": {
            "config.yaml": "version: 4\n",
            "bin/ffmpeg": "#!/bin/sh\n",
            "bin/ffprobe": "#!/bin/sh\n",
            "bin/yt-dlp": "#!/bin/sh\n",
        },
        # `doctor` live-probes every configured platform, and the Python engine
        # refreshes and re-saves the X cookie session while doing it. With the
        # runner's real HOME that writes into the operator's live
        # `~/.xpst/credentials`; pinning HOME keeps the probe inside the scratch
        # profile. The config has no accounts, so the payload is unchanged.
        "env": {
            "HOME": "PROFILE",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "network_probe": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "environment.network.detail",
        ],
        "compare": "stdout",
    },
    # ── the connectivity report (t_9cbfe766) ──────────────────────────────
    #
    # `health --json` is the read-only connectivity report: sources, the
    # canonical auth table, circuit breakers, state statistics, quotas, stored
    # session ages, the persisted cooldown view and the network probe. The
    # probe is pointed at a loopback listener so the ANSWER is deterministic
    # (an offline runner would otherwise report `online: false`), and the
    # detail — which carries a measured latency — is masked.
    #
    # `HOME` is pinned to the scratch profile for the same reason `doctor`'s is:
    # the Python engine refreshes and re-saves the X cookie session while
    # probing, which with the runner's real HOME writes into the operator's live
    # `~/.xpst/credentials`.
    {
        # A profile with no credentials at all: every provider short-circuits
        # before a socket opens, so the payload is the fresh-install document.
        "name": "health_no_credentials",
        "argv": ["health", "--json"],
        # `yt-dlp` is resolved from `XPST_YTDLP_PATH`, then `PATH`, then the
        # installer locations — all machine-dependent. A stub pins the source
        # row's `yt_dlp_path`/`yt_dlp_version` to the fixture.
        #
        # `ffmpeg` is pinned for a different reason: `health` builds a
        # `CrossPostEngine`, whose `__init__` constructs a `VideoProcessor` that
        # raises `FFmpegNotFoundError` when no binary resolves. On a runner with
        # no system ffmpeg the Python engine therefore died with a traceback
        # before printing anything, and the row failed as "stdout is not JSON"
        # rather than as a behaviour difference. The Rust engine has no
        # `VideoProcessor`, so the stub only makes the Python side runnable —
        # `health` reports no ffmpeg fact, so the payload is unchanged.
        "seed": {
            "config.yaml": "version: 4\n",
            "bin/ffmpeg": "#!/bin/sh\n",
            "bin/ffprobe": "#!/bin/sh\n",
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/ffmpeg", "bin/ffprobe", "bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "network_probe": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "network.detail",
        ],
        "compare": "stdout",
    },
    {
        # One platform configured (X, with a cookie file present) and one
        # disabled (Instagram): the canonical table reports the configured
        # provider `unverified` — the credential is stored but unproven — and
        # the disabled one `disabled`, which is the honest-`unavailable` shape.
        #
        # The live-probe verdict for X is masked (Python reaches the API, the
        # Rust engine reports `unverified`) and pinned Rust-side by
        # `health_reports_a_credentialed_provider_as_unverified`; every other
        # provider, and every other field of X's entry, is still compared.
        "name": "health_one_platform_configured",
        "argv": ["health", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  x:\n"
                "    enabled: true\n"
                "    username: parityuser\n"
                "    cookies_file: PROFILE/credentials/x_cookies.json\n"
                "  instagram:\n"
                "    enabled: false\n"
            ),
            "credentials/x_cookies.json": '{"auth_token": "parity"}',
            "bin/ffmpeg": "#!/bin/sh\n",
            "bin/ffprobe": "#!/bin/sh\n",
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/ffmpeg", "bin/ffprobe", "bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "network_probe": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "network.detail",
            # The interpreter-dependent source facts: `twikit_installed` and
            # `instagrapi_installed` are a property of the interpreter the
            # engine asks, not of the engine (the same reason `kb doctor`'s
            # `dependencies` finding is masked). Pinned Rust-side against a
            # stub interpreter in `crates/xpst-surface/src/ytdlp.rs`.
            "twikit_installed",
            "instagrapi_installed",
            # The live-probe verdict for the configured provider.
            "platforms.x.error",
            "platforms.x.details",
            "platforms.x.probe_class",
            "platforms.x.probe_error",
            "platforms.x.probe_retryable",
            "platforms.x.badge",
            "platforms.x.token_state",
            "platforms.x.badge_reason",
            "platforms.x.posting_error",
        ],
        "compare": "stdout",
    },
    {
        # A platform whose probe FAILS: a stored YouTube token document that is
        # not a usable credential. The Python engine reaches the network and
        # reports the credential's real verdict; the Rust engine has no live
        # transport, so it reports `unverified` with a named reason.
        #
        # The verdict fields are masked and pinned Rust-side by
        # `health_reports_a_credentialed_provider_as_unverified` in
        # `crates/xpst-cli/tests/health.rs`; everything else in the document —
        # sources, the other providers, quotas, sessions, cooldowns, state,
        # network, key order, separators — is still compared byte for byte.
        "name": "health_probe_fails",
        "argv": ["health", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: true\n"
                "    token_file: PROFILE/credentials/youtube_token.json\n"
            ),
            "credentials/youtube_token.json": (
                '{"token": "parity", "refresh_token": "r", '
                '"expiry": "2027-01-01T00:00:00Z"}'
            ),
            "bin/ffmpeg": "#!/bin/sh\n",
            "bin/ffprobe": "#!/bin/sh\n",
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/ffmpeg", "bin/ffprobe", "bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "network_probe": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "network.detail",
            # The live-probe verdict: Python reaches the API, the Rust engine
            # reports `unverified`. Named in the ledger's deviations.
            "error",
            "badge",
            "token_state",
            "badge_reason",
            "posting_error",
            "probe_class",
            "probe_error",
            "probe_retryable",
            "details",
        ],
        "compare": "stdout",
    },
    # ── the live authentication report (t_8ee50522) ───────────────────────
    #
    # `auth status --json` is the first command in the Rust engine that opens a
    # socket: one identity request per platform, no retries, no token refresh.
    # Every scenario below is chosen so the PYTHON engine reaches its verdict
    # WITHOUT a request — a missing credential, a disabled account, a token
    # document with no access token, a credential shape the read-only endpoint
    # cannot use — which makes the payload deterministic and keeps the fixture
    # offline. The rows that DO reach the network are masked and pinned
    # Rust-side by the unit tests in `crates/xpst-verify/src/identity.rs` and
    # `crates/xpst-verify/src/live_probe.rs`.
    #
    # `HOME` is pinned to the scratch profile for the same reason `health`'s is:
    # the Python engine refreshes and re-saves the X cookie session while
    # probing, which with the runner's real HOME writes into the operator's live
    # `~/.xpst/credentials`.
    #
    # The credential paths are ABSOLUTE (`PROFILE/...`), not `~/.xpst/...`: the
    # shipped `_fix_legacy_paths` rewrites a `~/.xpst/` prefix to the config
    # directory, and the config directory here is `<profile>/.xpst`, so a
    # relative default would point at a file the seed never wrote.
    {
        # A profile with no credentials at all: every provider short-circuits
        # before a socket opens, so the payload is the fresh-install document.
        # `yt-dlp` is pinned because TikTok's source check reports its resolved
        # path, which is a property of the host otherwise.
        "name": "auth_status_no_credentials",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": "version: 4\n",
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
        ],
        "compare": "stdout",
    },
    {
        # One platform configured (X in its official API v2 mode, with no
        # bearer token) and one disabled (Instagram). The v2 branch answers
        # `X_API_V2_NOT_CONFIGURED` locally, so no request is made and the
        # verdict is the shipped sentence.
        "name": "auth_status_one_platform_configured",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  x:\n"
                "    enabled: true\n"
                "    auth_mode: api_v2\n"
                "  instagram:\n"
                "    enabled: false\n"
            ),
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
        ],
        "compare": "stdout",
    },
    {
        # A platform whose probe FAILS: a stored YouTube token document that
        # carries a refresh token but no access token. The Python engine loads
        # it, finds it unusable and answers `YouTube credentials expired or
        # invalid` — locally, with no request — and the badge derives
        # `expiring` from the refresh token it does hold.
        "name": "auth_status_probe_fails",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: true\n"
                "    token_file: PROFILE/credentials/youtube_token.json\n"
            ),
            "credentials/youtube_token.json": '{"refresh_token": "r"}',
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
        ],
        "compare": "stdout",
    },
    {
        # A provider that HOLDS a credential and has NO read-only identity
        # endpoint in the Rust engine (Threads): the Rust probe answers the
        # named `unverified` placeholder — `probe_class: unverified`, a
        # `probe_error` sentence, `probe_retryable: true`, badge `unknown` —
        # instead of inventing a verdict. Python probes it through the uploader
        # and answers `THREADS_NOT_CONFIGURED` (the stored token alone is not
        # enough: `SessionManager.get_threads_token()` needs the user id too).
        #
        # The row pins the placeholder's SHAPE and its named reason, and masks
        # the places the two engines legitimately word differently, so the rest
        # of the document — the watchdog buckets, the summary line, every other
        # provider — is still byte-compared. Without this row the placeholder
        # could silently become a green badge.
        "name": "auth_status_unverified_placeholder",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  threads:\n"
                "    enabled: true\n"
                "  youtube:\n"
                "    enabled: false\n"
                "  x:\n"
                "    enabled: false\n"
                "  instagram:\n"
                "    enabled: false\n"
            ),
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "credential": {"threads_access_token": "parity-threads-token"},
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
            "platforms.threads.error",
            "platforms.threads.badge_reason",
            "platforms.threads.posting_error",
            "platforms.threads.probe_class",
            "platforms.threads.probe_error",
            "platforms.threads.probe_retryable",
            "platforms.threads.details",
            "platforms.threads.roles.video_destination.error",
            "platforms.threads.roles.video_destination.details",
            "platforms.threads.roles.analytics.error",
            "platforms.threads.roles.analytics.details",
            "platforms.threads.role_status.video_destination.error",
            "platforms.threads.role_status.video_destination.details",
            "platforms.threads.role_status.analytics.error",
            "platforms.threads.role_status.analytics.details",
            "providers.threads.error",
            "providers.threads.badge_reason",
            "providers.threads.posting_error",
            "providers.threads.probe_class",
            "providers.threads.probe_error",
            "providers.threads.probe_retryable",
            "providers.threads.details",
            "providers.threads.roles.video_destination.error",
            "providers.threads.roles.video_destination.details",
            "providers.threads.roles.analytics.error",
            "providers.threads.roles.analytics.details",
            "providers.threads.role_status.video_destination.error",
            "providers.threads.role_status.video_destination.details",
            "providers.threads.role_status.analytics.error",
            "providers.threads.role_status.analytics.details",
            "credential_health.needs_attention",
            "credential_health.entries",
        ],
        "compare": "stdout",
    },
    {
        # The opt-in gate itself: a profile that HOLDS a credential, run WITHOUT
        # `XPST_AUTH_STATUS_LIVE`. The Rust engine must not probe — the provider
        # answers the named `unverified` placeholder (`probe_class: unverified`,
        # a `probe_error` naming the reason, `probe_retryable: true`, badge
        # `unknown`) and no socket opens.
        #
        # Python has no such gate (the shipped command probes unconditionally),
        # so it answers the real verdict for the same profile. The row therefore
        # masks the places the two engines legitimately differ — the sentence,
        # the `details` block, the badge and the token state — and byte-compares
        # everything else: the platform set, the state, the watchdog buckets and
        # the summary line.
        #
        # Masking is also why this row cannot be the gate's only guard: with
        # `live_probe_opted_in()` forced to `true` the whole harness stays green,
        # because every field the gate changes is masked here. The gate is pinned
        # against the real binary by `crates/xpst-cli/tests/auth_status_gate.rs`.
        "name": "auth_status_offline_without_the_opt_in",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: true\n"
                "    token_file: PROFILE/credentials/youtube_token.json\n"
            ),
            # A token document with no access token: Python decides it locally
            # (`YouTube credentials expired or invalid`) without a request, so
            # the row is hermetic on both sides even though only one of them is
            # gated.
            "credentials/youtube_token.json": '{"refresh_token": "r"}',
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
            "platforms.youtube.error",
            "platforms.youtube.badge",
            "platforms.youtube.badge_label",
            "platforms.youtube.badge_reason",
            "platforms.youtube.posting_error",
            "platforms.youtube.probe_class",
            "platforms.youtube.probe_error",
            "platforms.youtube.probe_retryable",
            "platforms.youtube.details",
            "platforms.youtube.token_state",
            "platforms.youtube.badge_action",
            "platforms.youtube.roles.source.error",
            "platforms.youtube.role_status.source.error",
            "platforms.youtube.roles.source.details",
            "platforms.youtube.role_status.source.details",
            "platforms.youtube.roles.video_destination.error",
            "platforms.youtube.role_status.video_destination.error",
            "platforms.youtube.roles.video_destination.details",
            "platforms.youtube.role_status.video_destination.details",
            "platforms.youtube.roles.analytics.error",
            "platforms.youtube.role_status.analytics.error",
            "platforms.youtube.roles.analytics.details",
            "platforms.youtube.role_status.analytics.details",
            "providers.youtube.error",
            "providers.youtube.badge",
            "providers.youtube.badge_label",
            "providers.youtube.badge_reason",
            "providers.youtube.posting_error",
            "providers.youtube.probe_class",
            "providers.youtube.probe_error",
            "providers.youtube.probe_retryable",
            "providers.youtube.details",
            "providers.youtube.token_state",
            "providers.youtube.badge_action",
            "providers.youtube.roles.source.error",
            "providers.youtube.role_status.source.error",
            "providers.youtube.roles.source.details",
            "providers.youtube.role_status.source.details",
            "providers.youtube.roles.video_destination.error",
            "providers.youtube.role_status.video_destination.error",
            "providers.youtube.roles.video_destination.details",
            "providers.youtube.role_status.video_destination.details",
            "providers.youtube.roles.analytics.error",
            "providers.youtube.role_status.analytics.error",
            "providers.youtube.roles.analytics.details",
            "providers.youtube.role_status.analytics.details",
            "badges.youtube",
            "credential_health.needs_attention",
            "credential_health.unverifiable",
            "credential_health.entries",
            "credential_health.summary_line",
        ],
        "compare": "stdout",
    },
    {
        # A DISABLED provider that still holds a credential, and that credential
        # is dead: the token document carries a refresh token but no access
        # token, so `_get_service_direct` raises the shipped sentence. The
        # collector probes the stored credential read-only (no request) and
        # records `details.stored_credential`, which is what
        # `credential_health.disabled_but_dead` and the `; disabled but holding
        # a dead credential: …` clause of `summary_line` are built from.
        #
        # This is the row that would have caught the branch being dropped: with
        # it missing, `disabled_but_dead` is structurally always empty.
        "name": "auth_status_disabled_but_dead",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: false\n"
                "    token_file: PROFILE/credentials/youtube_token.json\n"
            ),
            "credentials/youtube_token.json": '{"refresh_token": "r"}',
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
        ],
        "compare": "stdout",
    },
    {
        # A browser-session credential: X in `cookies` mode with a cookie jar on
        # disk. The read-only identity endpoint (`GET /2/users/me`) needs a
        # bearer token, so the Rust engine answers `unsupported` with a sentence
        # and sends nothing; Python probes through twikit, which fails closed on
        # a synthetic jar.
        #
        # The verdict fields are masked (Python's sentence is twikit's, and on a
        # runner that can reach X it is a live answer) and pinned Rust-side by
        # `a_cookie_session_is_unsupported_not_a_failed_call` in
        # `crates/xpst-verify/src/identity.rs`; every other field of the document
        # — the other providers, quotas, key order, separators — is still
        # compared byte for byte.
        #
        # The sentence reaches the document in six places (the platform entry,
        # its three role rows, `providers` — the same object twice — and the
        # watchdog's `needs_attention`/`entries`), so each is named rather than
        # masking `error` at any depth, which would hide every other provider's
        # verdict too.
        "name": "auth_status_cookie_session",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  x:\n"
                "    enabled: true\n"
                "    auth_mode: cookies\n"
                "    cookies_file: PROFILE/credentials/x_cookies.json\n"
            ),
            "credentials/x_cookies.json": '{"auth_token": "parity", "ct0": "parity"}',
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
            "platforms.x.error",
            "platforms.x.badge_reason",
            "platforms.x.token_state",
            "platforms.x.posting_error",
            "platforms.x.roles.source.error",
            "platforms.x.roles.video_destination.error",
            "platforms.x.roles.analytics.error",
            "platforms.x.role_status.source.error",
            "platforms.x.role_status.video_destination.error",
            "platforms.x.role_status.analytics.error",
            "providers.x.error",
            "providers.x.badge_reason",
            "providers.x.token_state",
            "providers.x.posting_error",
            "providers.x.roles.source.error",
            "providers.x.roles.video_destination.error",
            "providers.x.roles.analytics.error",
            "providers.x.role_status.source.error",
            "providers.x.role_status.video_destination.error",
            "providers.x.role_status.analytics.error",
            "credential_health.needs_attention",
            "credential_health.entries",
        ],
        "compare": "stdout",
    },
    {
        # Instagram in `graph_api` mode with a token and NO ig id. Python's
        # `_graph_api_probe` targets `/me` with the token alone — the ig id is a
        # *posting* requirement, not a status-probe one — so it reaches the
        # network, and the Rust probe does the same.
        #
        # `dead_endpoints` pins `XPST_GRAPH_API_BASE` at a refused loopback port,
        # so BOTH engines answer `Graph API probe failed: All connection
        # attempts failed` and the whole document is byte-compared — no mask on
        # the sentence, and no packet off the machine. Before this the row
        # recorded whatever the real Meta API said to a synthetic token
        # (`HTTP 400` on a networked runner, a connect error on an offline one),
        # which is a fixture that only passed because the runner had a network.
        #
        # The branch is pinned Rust-side by
        # `graph_instagram_probes_me_without_an_ig_id` in
        # `crates/xpst-verify/src/identity.rs`.
        "name": "auth_status_graph_without_ig_id",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  instagram:\n"
                "    enabled: true\n"
                "    auth_mode: graph_api\n"
                "    graph_access_token: parity-token\n"
            ),
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "dead_endpoints": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
        ],
        "compare": "stdout",
    },
    {
        # A DISABLED provider whose stored credential is EXPIRED: the token
        # document carries an access token, a refresh token and an expiry in the
        # past. Python's `_get_service_direct` refreshes before it calls
        # `channels.list`, the refresh fails, and the uploader answers the
        # shipped sentence — no request reaches YouTube. The Rust probe never
        # refreshes, so it answers `expired` from the stored expiry alone: same
        # verdict, same sentence, same `stored_credential` block, same
        # `disabled_but_dead` bucket.
        #
        # `dead_endpoints` pins the token's `token_uri` (via `DEAD_ENDPOINT`) and
        # `XPST_YOUTUBE_API_BASE` at a refused loopback port, so the refresh
        # Python attempts never leaves the machine. Without it the row reached
        # `oauth2.googleapis.com` for real on every run.
        #
        # `expires_in_seconds` is the one wall-clock value in the payload (it is
        # `expiry - now`), so it is masked; everything else is byte-compared.
        "name": "auth_status_disabled_expired",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: false\n"
                "    token_file: PROFILE/credentials/youtube_token.json\n"
            ),
            "credentials/youtube_token.json": json.dumps(
                {
                    "token": "synthetic-access-token",
                    "refresh_token": "synthetic-refresh-token",
                    "token_uri": "DEAD_ENDPOINT/token",
                    "client_id": "synthetic-client-id.apps.googleusercontent.com",
                    "client_secret": "synthetic-client-secret",
                    "scopes": ["https://www.googleapis.com/auth/youtube.upload"],
                    "expiry": "2020-01-01T00:00:00Z",
                }
            ),
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "dead_endpoints": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
            "expires_in_seconds",
            "days_left",
        ],
        "compare": "stdout",
    },
    {
        # The same expired document on an ENABLED provider: the verdict is
        # `degraded` with the shipped sentence and the `expiring` badge (a
        # refresh token exists), and the watchdog puts it in `unverifiable`
        # rather than `needs_attention` — a refresh may fix it, so it is not a
        # demand for the password.
        #
        # `dead_endpoints` keeps Python's refresh attempt on the machine (see
        # `auth_status_disabled_expired`).
        "name": "auth_status_enabled_expired",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: true\n"
                "    token_file: PROFILE/credentials/youtube_token.json\n"
            ),
            "credentials/youtube_token.json": json.dumps(
                {
                    "token": "synthetic-access-token",
                    "refresh_token": "synthetic-refresh-token",
                    "token_uri": "DEAD_ENDPOINT/token",
                    "client_id": "synthetic-client-id.apps.googleusercontent.com",
                    "client_secret": "synthetic-client-secret",
                    "scopes": ["https://www.googleapis.com/auth/youtube.upload"],
                    "expiry": "2020-01-01T00:00:00Z",
                }
            ),
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "dead_endpoints": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
            "expires_in_seconds",
            "days_left",
        ],
        "compare": "stdout",
    },
    {
        # A stored YouTube token whose expiry is still in the FUTURE. Python's
        # `_get_service_direct` refreshes BEFORE it calls `channels.list`, so it
        # reports the REFRESH's failure and never reaches YouTube. The Rust
        # probe never refreshes, so it sends the stored token and reports the
        # provider's own answer.
        #
        # `dead_endpoints` pins the token's `token_uri` (via `DEAD_ENDPOINT`) and
        # `XPST_YOUTUBE_API_BASE` at a refused loopback port, so neither engine
        # leaves the machine: Python's refresh answers
        # `Health check failed: ('HTTPConnectionPool(host='127.0.0.1', port=1): …')`
        # and the Rust probe answers `no reply: All connection attempts failed`.
        #
        # Every verdict field agrees — `expired_refreshable`, the `expiring`
        # badge, the `unverifiable` bucket, `details: {}`, `probe_class: null` —
        # and only the sentence differs, because it names a different failed
        # call. That sentence reaches the document in six places (the platform
        # entry, its three role rows, `providers`, and the watchdog's
        # `needs_attention`/`entries`), so each is named rather than masking
        # `error` at any depth. The branch is pinned Rust-side by
        # `a_future_expiry_is_sent_and_the_provider_answers` in
        # `crates/xpst-verify/src/identity.rs`.
        #
        # `expires_in_seconds` and `days_left` are `expiry - now`, so they are
        # the only wall-clock values in the payload.
        "name": "auth_status_future_expiry",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: true\n"
                "    token_file: PROFILE/credentials/youtube_token.json\n"
            ),
            "credentials/youtube_token.json": json.dumps(
                {
                    "token": "synthetic-bogus-access-token",
                    "refresh_token": "synthetic-refresh-token",
                    "token_uri": "DEAD_ENDPOINT/token",
                    "client_id": "synthetic-client-id.apps.googleusercontent.com",
                    "client_secret": "synthetic-client-secret",
                    "scopes": ["https://www.googleapis.com/auth/youtube.upload"],
                    "expiry": "2030-01-01T00:00:00Z",
                }
            ),
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "dead_endpoints": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
            "expires_in_seconds",
            "days_left",
            "platforms.youtube.error",
            "platforms.youtube.badge_reason",
            "platforms.youtube.posting_error",
            "platforms.youtube.roles.source.error",
            "platforms.youtube.roles.video_destination.error",
            "platforms.youtube.roles.analytics.error",
            "platforms.youtube.role_status.source.error",
            "platforms.youtube.role_status.video_destination.error",
            "platforms.youtube.role_status.analytics.error",
            "providers.youtube.error",
            "providers.youtube.badge_reason",
            "providers.youtube.posting_error",
            "providers.youtube.roles.source.error",
            "providers.youtube.roles.video_destination.error",
            "providers.youtube.roles.analytics.error",
            "providers.youtube.role_status.source.error",
            "providers.youtube.role_status.video_destination.error",
            "providers.youtube.role_status.analytics.error",
            "credential_health.needs_attention",
            "credential_health.unverifiable",
            "credential_health.entries",
        ],
        "compare": "stdout",
    },
    {
        # X in `api_v2` with the OAuth 1.0a user-context quartet and NO bearer
        # token — the shape `xpst connect x` writes, so the shape a real X
        # account has. `_check_health_api_v2` signs `GET /2/users/me` with
        # `AsyncOAuth1Client` and reports the provider's own 401; the Rust probe
        # signs the same call with the same quartet.
        #
        # `dead_endpoints` pins `XPST_X_API_BASE` at a refused loopback port on
        # BOTH sides (the shipped engine honours it through `x_api_base()`), so
        # the whole document byte-compares: httpx's `ConnectError` text and the
        # Rust transport's reproduction of it are the same sentence, and no
        # packet leaves the machine. Before this row the Rust engine answered
        # `X_API_V2_NOT_CONFIGURED: API credentials are missing` — a false
        # sentence about four configured credentials.
        #
        # The branch is pinned Rust-side by
        # `an_oauth1_quartet_signs_the_identity_call` and
        # `the_oauth1_signature_matches_python` in
        # `crates/xpst-verify/src/identity.rs` / `tests/oauth1_vectors.rs`.
        "name": "auth_status_x_oauth1_quartet",
        "argv": ["auth", "status", "--json"],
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
            ),
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "dead_endpoints": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
        ],
        "compare": "stdout",
    },
    {
        # A self-hosted Bluesky PDS. `accounts.bluesky.service` is a real
        # dataclass field (`BlueskyAccountConfig.service`, default
        # `https://bsky.social`), so `_merge_config` copies it off config.yaml
        # and `BlueskyUploader.service` probes THAT host. The Rust config view
        # only copies keys the captured defaults carry, so `service` had to be
        # added to `capture_provider_registry.py`'s `ACCOUNT_FIELDS` — without
        # it the field was dropped and the probe went to `bsky.social`, getting a
        # real 401 where Python reported a connect failure against the PDS.
        #
        # `dead_endpoints` pins `XPST_BLUESKY_SERVICE` at the same refused
        # loopback port, so both engines answer
        # `BLUESKY_HEALTH_ERROR: All connection attempts failed` and the whole
        # document byte-compares — including `details: {"auth_mode":
        # "app_password"}`, which every Bluesky failure path carries
        # (`src/xpst/platforms/bluesky.py:705,713,723,731,738`) and the Rust
        # probe used to write as `{}`.
        #
        # The branch is pinned Rust-side by
        # `a_self_hosted_pds_is_probed_at_its_own_host` and
        # `every_bluesky_failure_carries_the_auth_mode_detail` in
        # `crates/xpst-verify/src/identity.rs`.
        "name": "auth_status_bluesky_self_hosted_pds",
        "argv": ["auth", "status", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  bluesky:\n"
                "    enabled: true\n"
                "    identifier: someone.test\n"
                "    service: DEAD_ENDPOINT\n"
            ),
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "credential": {"bluesky_app_password": "synthetic-app-password"},
        "executable": ["bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_AUTH_STATUS_LIVE": "1",
        },
        "dead_endpoints": True,
        "mask": [
            "checked_at",
            "checked_at_iso",
            "check_age_seconds",
            "generated_at",
            "generated_at_iso",
        ],
        "compare": "stdout",
    },
    {
        "name": "kb_course_empty",
        "argv": ["kb", "course", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "kb_course_populated",
        "argv": ["kb", "course", "--json"],
        "seed": KB_STORE,
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "kb_course_area_filter",
        "argv": ["kb", "course", "--area", "a1", "--json"],
        "seed": KB_STORE,
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "kb_course_unknown_area",
        "argv": ["kb", "course", "--area", "nope", "--json"],
        "seed": KB_STORE,
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "kb_doctor_empty",
        "argv": ["kb", "doctor", "--json"],
        "seed": {"config.yaml": "version: 4\n"},
        "env": {"XPST_HOME": "PROFILE"},
        "mask_findings": ["dependencies"],
        "compare": "json",
    },
    {
        "name": "kb_doctor_populated",
        "argv": ["kb", "doctor", "--json"],
        "seed": KB_STORE,
        "env": {"XPST_HOME": "PROFILE"},
        "mask_findings": ["dependencies"],
        "compare": "json",
    },
    {
        # A dangling membership reference and a stale `area_id` back-pointer are
        # both errors, so the command exits 1 after printing the report.
        "name": "kb_doctor_orphans",
        "argv": ["kb", "doctor", "--json"],
        "seed": {
            "config.yaml": "version: 4\n",
            "knowledge/default/nuggets.json": (
                '{"n1": {"id": "n1", "point": "One", "source_video_id": "v", '
                '"timestamp_start": 0.0, "timestamp_end": 1.0, "area_id": "gone"}}'
            ),
            "knowledge/default/areas.json": (
                '{"a1": {"id": "a1", "label": "Alpha", "nugget_ids": ["n1", "missing"], '
                '"order_index": 0}}'
            ),
        },
        "env": {"XPST_HOME": "PROFILE"},
        "mask_findings": ["dependencies"],
        "allow_nonzero": True,
        "compare": "json",
    },
    {
        # `Manifest.source_count()` is `len(data["sources"])`, so a list counts
        # its items rather than reporting zero.
        "name": "kb_doctor_manifest_sources_list",
        "argv": ["kb", "doctor", "--json"],
        "seed": {
            "config.yaml": "version: 4\n",
            "knowledge/default/manifest.json": (
                '{"schema_version": 1, "sources": ["a", "b", "c"], "aliases": {}}'
            ),
        },
        "env": {"XPST_HOME": "PROFILE"},
        "mask_findings": ["dependencies"],
        "compare": "json",
    },
    {
        "name": "kb_query_hits",
        "argv": ["kb", "query", "ing", "--json"],
        "seed": KB_STORE,
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "kb_query_limit",
        "argv": ["kb", "query", "ing", "--limit", "2", "--json"],
        "seed": KB_STORE,
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "kb_query_no_hits",
        "argv": ["kb", "query", "zzz", "--json"],
        "seed": KB_STORE,
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "search_hits",
        "argv": ["search", "ing", "--json"],
        "seed": KB_STORE,
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "search_no_hits",
        "argv": ["search", "zzz", "--json"],
        "seed": KB_STORE,
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        "name": "schedule_remove_ok",
        "argv": ["schedule", "remove", "id-1", "--json"],
        "seed": {
            "config.yaml": "version: 4\n",
            "schedule.json": (
                '[{"id": "id-1", "caption": "c", '
                '"scheduled_time": "2026-01-01T00:00:00+00:00", "status": "pending"}]'
            ),
        },
        "files": ["schedule.json"],
        "compare": "json",
    },
    # ── tranche 4: best-time, generate, byo set, kb migrate-store ──────────
    {
        "name": "best_time_empty",
        "argv": ["best-time", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # The ledger rows cover the four rules that change the answer: the
        # first snapshot per (platform, captured_at) wins, a `failed`
        # collection is not a measurement, a zero-view row is skipped, and a
        # timestamp that will not parse is dropped.
        "name": "best_time_seeded",
        "argv": ["best-time", "--json"],
        "seed": {},
        "sqlite": {"analytics.db": ANALYTICS_STATEMENTS},
        "compare": "stdout",
    },
    {
        "name": "best_time_platform",
        "argv": ["best-time", "--platform", "x", "--json"],
        "seed": {},
        "sqlite": {"analytics.db": ANALYTICS_STATEMENTS},
        "compare": "stdout",
    },
    {
        "name": "best_time_platform_missing",
        "argv": ["best-time", "-p", "threads", "--json"],
        "seed": {},
        "sqlite": {"analytics.db": ANALYTICS_STATEMENTS},
        "compare": "stdout",
    },
    {
        "name": "generate_caption_x",
        "argv": [
            "generate", "caption", "--text",
            "Routing is hard. Concurrency tuning matters a lot for throughput. "
            "Learn caching today.",
            "--platform", "x", "--json",
        ],
        "seed": {},
        "compare": "stdout",
    },
    {
        # No sentence survives the `len > 10` filter, so the generator returns
        # the three fixed captions — which carry no `style` key at all.
        "name": "generate_caption_fallback",
        "argv": ["generate", "caption", "--text", "Hi there.", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `` is Unicode-aware, so `ünïcode` contributes no `code` keyword.
        "name": "generate_caption_unicode",
        "argv": [
            "generate", "caption", "--text",
            "Café culture is booming. Ünïcode matters a lot here. Learn more today.",
            "--platform", "threads", "--json",
        ],
        "seed": {},
        "compare": "stdout",
    },
    {
        "name": "generate_ideas",
        "argv": ["generate", "ideas", "--topic", "rust engines", "--count", "3", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # The payload echoes the raw `--topic`; the templates use the default.
        "name": "generate_ideas_blank_topic",
        "argv": ["generate", "ideas", "--topic", "   ", "--count", "1", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    # ── suggest-caption ────────────────────────────────────────────────────
    #
    # The seed is the filename stem, and the fixture pins the FALLBACK branch:
    # `XPST_KB_WHISPER_MODEL` names a model faster-whisper rejects, so the
    # transcriber raises before it can download anything, on a venv with the
    # `knowledge` extra and on one without. `HF_HUB_OFFLINE=1` plus an empty
    # `HF_HOME` inside the scratch profile make that a property of the fixture
    # rather than of the host's network and cache. The Rust engine has no ASR
    # path, so it always answers this branch — the ledger records the
    # divergence for a machine that does have a resolvable model.
    {
        "name": "suggest_caption_stem_fallback",
        "argv": ["suggest-caption", "PROFILE/media/my_clip-final.mp4", "--json"],
        "seed": {"media/my_clip-final.mp4": "x" * 64},
        "env": {
            "XPST_KB_WHISPER_MODEL": "xpst-parity-no-such-model",
            "HF_HUB_OFFLINE": "1",
            "HF_HOME": "PROFILE/hf-empty",
        },
        "compare": "stdout",
    },
    {
        # `--platform x` narrows the character limit to 280.
        "name": "suggest_caption_x",
        "argv": [
            "suggest-caption", "PROFILE/media/rust_engine_tour.v2.mp4",
            "--platform", "x", "--json",
        ],
        "seed": {"media/rust_engine_tour.v2.mp4": "x" * 64},
        "env": {
            "XPST_KB_WHISPER_MODEL": "xpst-parity-no-such-model",
            "HF_HUB_OFFLINE": "1",
            "HF_HOME": "PROFILE/hf-empty",
        },
        "compare": "stdout",
    },
    {
        # An unknown platform falls back to 2200 in `PLATFORM_CHAR_LIMITS.get`.
        "name": "suggest_caption_unknown_platform",
        "argv": [
            "suggest-caption", "PROFILE/media/my_clip-final.mp4",
            "--platform", "mastodon", "--json",
        ],
        "seed": {"media/my_clip-final.mp4": "x" * 64},
        "env": {
            "XPST_KB_WHISPER_MODEL": "xpst-parity-no-such-model",
            "HF_HUB_OFFLINE": "1",
            "HF_HOME": "PROFILE/hf-empty",
        },
        "compare": "stdout",
    },
    {
        # A stem with no sentence longer than 10 characters takes the
        # generator's fixed-caption branch, whose dicts carry no `style` key.
        "name": "suggest_caption_no_sentences",
        "argv": ["suggest-caption", "PROFILE/media/hi.mp4", "--json"],
        "seed": {"media/hi.mp4": "x" * 64},
        "env": {
            "XPST_KB_WHISPER_MODEL": "xpst-parity-no-such-model",
            "HF_HUB_OFFLINE": "1",
            "HF_HOME": "PROFILE/hf-empty",
        },
        "compare": "stdout",
    },
    {
        # `click.Path(exists=True)` rejects the argument before the body runs:
        # exit 2, empty stdout. The sentence itself is pinned by the handler's
        # own unit test (`a_missing_video_path_is_clicks_usage_error`), because
        # the harness compares stdout and the exit code, not stderr.
        "name": "suggest_caption_missing_file",
        "argv": ["suggest-caption", "PROFILE/media/nope.mp4", "--json"],
        "seed": {},
        "env": {
            "XPST_KB_WHISPER_MODEL": "xpst-parity-no-such-model",
            "HF_HUB_OFFLINE": "1",
            "HF_HOME": "PROFILE/hf-empty",
        },
        "compare": "stdout",
    },
    {
        "name": "byo_set_ok",
        "argv": ["byo", "set", "instagram", "--app-id", "1234567890", "--json"],
        "seed": {},
        "env": {"XPST_INSTAGRAM_APP_SECRET": "SYNTHETIC_instagram_app_secret_0001"},
        "compare": "stdout",
    },
    {
        "name": "byo_set_tiktok",
        "argv": ["byo", "set", "tiktok", "--app-id", "awabc123def", "--json"],
        "seed": {},
        "env": {"XPST_TIKTOK_CLIENT_SECRET": "secret-value-1"},
        "compare": "stdout",
    },
    {
        "name": "byo_set_rejected",
        "argv": ["byo", "set", "instagram", "--app-id", "12", "--app-secret", "short", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        "name": "byo_set_unknown_platform",
        "argv": ["byo", "set", "nope", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        "name": "byo_set_not_configurable",
        "argv": ["byo", "set", "messenger", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        "name": "kb_migrate_store_empty",
        "argv": ["kb", "migrate-store", "--json"],
        "seed": {},
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        # Python raises an uncaught `ValueError` (empty stdout, exit 1); the
        # Rust engine prints the exception line on stderr and exits 1.
        "name": "kb_migrate_store_bad_workspace",
        "argv": ["kb", "migrate-store", "--workspace", "../escape", "--json"],
        "seed": {},
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "exit",
    },
    # ── readiness (t_ff0ed405) ────────────────────────────────────────────
    #
    # The `python` row is the one recorded divergence: a Rust binary has no
    # Python runtime to version, so it reports the engine instead. The row keeps
    # its id, label, ok, severity and action and only its message/details are
    # masked, so a dropped or reordered row still fails the comparison.
    {
        "name": "readiness_pristine",
        "argv": ["readiness", "--json"],
        "seed": {"bin/ffmpeg": FFMPEG_STUB, "bin/yt-dlp": YTDLP_STUB},
        "executable": ["bin/ffmpeg", "bin/yt-dlp"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "mask_checks": ["python"],
        "compare": "json",
    },
    {
        "name": "readiness_configured",
        "argv": ["readiness", "--json"],
        "seed": {
            "bin/ffmpeg": FFMPEG_STUB,
            "bin/yt-dlp": YTDLP_STUB,
            "credentials/youtube_token.json": "{}",
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  tiktok:\n"
                "    username: someone\n"
                "  instagram:\n"
                "    enabled: true\n"
                "    auth_mode: session\n"
                "  bluesky:\n"
                "    enabled: true\n"
                "    identifier: someone.bsky.social\n"
            ),
        },
        "executable": ["bin/ffmpeg", "bin/yt-dlp"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "mask_checks": ["python"],
        "compare": "json",
    },
    {
        # An acknowledged unofficial path is still reported, but no longer as a
        # warning: the operator's choice is on the record.
        "name": "readiness_ban_risk_acknowledged",
        "argv": ["readiness", "--json"],
        "seed": {
            "bin/ffmpeg": FFMPEG_STUB,
            "bin/yt-dlp": YTDLP_STUB,
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  instagram:\n"
                "    enabled: true\n"
                "    auth_mode: session\n"
            ),
            "ban_risk_acknowledgements.json": json.dumps(
                {
                    "version": 1,
                    "acknowledgements": {
                        "instagram": {
                            "platform": "instagram",
                            "auth_mode": "session",
                            "ban_risk": "unofficial_private_api",
                            "acknowledged_at": "2026-01-01T00:00:00+0000",
                            "surface": "xpst connect instagram",
                            "operator_choice": True,
                        }
                    },
                },
                indent=2,
                sort_keys=True,
            ),
        },
        "executable": ["bin/ffmpeg", "bin/yt-dlp"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "mask_checks": ["python"],
        "compare": "json",
    },
    {
        # A local source folder, an official X route and two enabled-but-empty
        # destinations: the source row flips to ready and the destination rows
        # keep their per-platform verdicts.
        "name": "readiness_local_source_and_ready_destination",
        "argv": ["readiness", "--json"],
        "seed": {
            "bin/ffmpeg": FFMPEG_STUB,
            "bin/yt-dlp": YTDLP_STUB,
            "media/.keep": "",
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  local:\n"
                "    path: PROFILE/media\n"
                "  x:\n"
                "    auth_mode: api_v2\n"
                "    bearer_token: synthetic-bearer-token\n"
                "  threads:\n"
                "    enabled: true\n"
                "  messenger:\n"
                "    enabled: true\n"
                "    page_access_token: synthetic-page-token\n"
            ),
        },
        "executable": ["bin/ffmpeg", "bin/yt-dlp"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "mask_checks": ["python"],
        "compare": "json",
    },
    {
        # TikTok's sandbox route is `blocked_external_review`, not
        # `unconfigured`: the provider has not approved the upload app.
        "name": "readiness_tiktok_sandbox_blocked",
        "argv": ["readiness", "--json"],
        "seed": {
            "bin/ffmpeg": FFMPEG_STUB,
            "bin/yt-dlp": YTDLP_STUB,
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  tiktok:\n"
                "    sandbox: true\n"
                "    client_key: synthetic-client-key\n"
                "    access_token: synthetic-access-token\n"
            ),
        },
        "executable": ["bin/ffmpeg", "bin/yt-dlp"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "mask_checks": ["python"],
        "compare": "json",
    },
    {
        # `--fix` creates the four required folders and reports each one. The
        # config file is left as written (Python rewrites it from the model);
        # the payload is identical, which is what this row pins.
        "name": "readiness_fix",
        "argv": ["readiness", "--fix", "--json"],
        "seed": {"bin/ffmpeg": FFMPEG_STUB, "bin/yt-dlp": YTDLP_STUB},
        "executable": ["bin/ffmpeg", "bin/yt-dlp"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "config_dir": ".xpst",
        "mask_checks": ["python"],
        "compare": "json",
    },
    {
        "name": "readiness_fix_already_created",
        "argv": ["readiness", "--fix", "--json"],
        "seed": {
            "bin/ffmpeg": FFMPEG_STUB,
            "bin/yt-dlp": YTDLP_STUB,
            "credentials/.keep": "",
            "downloads/.keep": "",
            "logs/.keep": "",
            "backups/.keep": "",
        },
        "executable": ["bin/ffmpeg", "bin/yt-dlp"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "config_dir": ".xpst",
        "mask_checks": ["python"],
        "compare": "json",
    },
    {
        # `--config` names the file the repair reports as saved, verbatim.
        "name": "readiness_fix_with_config_path",
        "argv": ["--config", "PROFILE/alt.yaml", "readiness", "--fix", "--json"],
        "seed": {
            "bin/ffmpeg": FFMPEG_STUB,
            "bin/yt-dlp": YTDLP_STUB,
            "alt.yaml": "version: 4\n",
        },
        "executable": ["bin/ffmpeg", "bin/yt-dlp"],
        # `--fix` also creates the default `~/.xpst/{downloads,logs}`. Without a
        # pinned HOME that is the runner's real home, so the row recorded
        # "created" on a machine with no `~/.xpst` and nothing on one that has
        # it — the fixture was machine-dependent. Pin HOME inside the profile.
        "env": {
            "HOME": "PROFILE",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "mask_checks": ["python"],
        "compare": "json",
    },
    {
        # A configured `video.download_dir` is created where the config says,
        # not at the default: `--fix` reads the document, not the model.
        "name": "readiness_fix_custom_download_dir",
        "argv": ["readiness", "--fix", "--json"],
        "seed": {
            "bin/ffmpeg": FFMPEG_STUB,
            "bin/yt-dlp": YTDLP_STUB,
            "config.yaml": "version: 4\nvideo:\n  download_dir: PROFILE/media\n",
        },
        "executable": ["bin/ffmpeg", "bin/yt-dlp"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "config_dir": ".xpst",
        "mask_checks": ["python"],
        "compare": "json",
    },
    # ── preflight (t_189d591d) ────────────────────────────────────────────
    #
    # `preflight` is the config-aware route plan. Every row is a `stdout` byte
    # case: Python prints `json.dumps` defaults, so a key-order or separator
    # regression is visible to `cmp` and not only to a structural diff.
    #
    # Media rows pin `XPST_FFPROBE_PATH` to a seeded stand-in that prints a fixed
    # probe document — without it every media verdict would be a property of the
    # host's codecs. `--transform` rows also pin `XPST_FFMPEG_PATH`, because the
    # rendition decision builds a `VideoProcessor`, which verifies the binary by
    # running `ffmpeg -version`.
    {
        # A pristine profile: the default config enables YouTube, X, Instagram
        # and TikTok, and no media means a text post routed to X.
        "name": "preflight_pristine",
        "argv": ["preflight", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        "name": "preflight_text_body",
        "argv": ["preflight", "--json", "--text", "hello"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `--format video` with no media: every destination is a `failed` row
        # carrying MEDIA_REQUIRED, and nothing would publish (exit 1).
        "name": "preflight_format_video_without_media",
        "argv": ["preflight", "--json", "--format", "video"],
        "seed": {},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # An explicit destination that cannot take the format: the refusal
        # carries the envelope, and the state is `unsupported_format`.
        "name": "preflight_platform_youtube_text",
        "argv": ["preflight", "--json", "--platforms", "youtube"],
        "seed": {},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A destination xPST has no capability profile for: `envelope: null`,
        # `constraints: {}`, and the UNKNOWN_PLATFORM blocker.
        "name": "preflight_platform_unknown",
        "argv": ["preflight", "--json", "--platforms", "bogus"],
        "seed": {},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # `--platforms ","` is a malformed request, not "nothing is connected":
        # NO_DESTINATIONS and exit 2.
        "name": "preflight_platform_empty",
        "argv": ["preflight", "--json", "--platforms", ","],
        "seed": {},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # Nothing enabled: one actionable NO_CONNECTED_ACCOUNTS error, exit 2.
        "name": "preflight_nothing_connected",
        "argv": ["preflight", "--json"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: false\n"
                "  x:\n"
                "    enabled: false\n"
                "  instagram:\n"
                "    enabled: false\n"
                "  tiktok:\n"
                "    enabled: false\n"
            )
        },
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # X has no per-post private mode on any route: the request is honoured
        # as an ADVISORY (the post is public there), never a refusal.
        "name": "preflight_visibility_private_x",
        "argv": ["preflight", "--json", "--visibility", "private"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # TikTok's browser route cannot set the audience, so a private request is
        # REFUSED (VISIBILITY_UNAVAILABLE) rather than published publicly.
        "name": "preflight_visibility_private_tiktok_browser",
        "argv": ["preflight", "--json", "--visibility", "private", "--platforms", "tiktok"],
        "seed": {
            "config.yaml": "version: 4\naccounts:\n  tiktok:\n    publish_mode: browser\n"
        },
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A caption past X's 280-character ceiling: the refusal names both
        # numbers and the envelope, and the state is `unsupported_format`.
        "name": "preflight_caption_too_long",
        "argv": ["preflight", "--json", "--text", LONG_CAPTION],
        "seed": {},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # Every destination enabled with credentials present: the auth rows flip
        # to ready and the ban-risk advisory still rides along on Instagram.
        "name": "preflight_configured_all",
        "argv": ["preflight", "--json", "--all"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  youtube:\n"
                "    enabled: true\n"
                "    token_file: PROFILE/credentials/youtube_token.json\n"
                "  x:\n"
                "    enabled: true\n"
                "    auth_mode: cookies\n"
                "    cookies_file: PROFILE/credentials/x_cookies.json\n"
                "  instagram:\n"
                "    enabled: true\n"
                "    auth_mode: session\n"
                "    session_file: PROFILE/credentials/instagram_session.json\n"
                "  tiktok:\n"
                "    enabled: true\n"
                "    publish_mode: browser\n"
                "  threads:\n"
                "    enabled: true\n"
                "    graph_access_token: tok\n"
                "    threads_user_id: 42\n"
                "  facebook:\n"
                "    enabled: true\n"
                "    page_id: '1000'\n"
                "    page_access_token: tok\n"
                "  bluesky:\n"
                "    enabled: true\n"
                "    identifier: someone.bsky.social\n"
                "  rumble:\n"
                "    enabled: true\n"
            ),
            "credentials/youtube_token.json": "{}",
            "credentials/x_cookies.json": "{}",
            "credentials/instagram_session.json": "{}",
            "credentials/tiktok_cookies.txt": "# Netscape HTTP Cookie File\n",
        },
        "compare": "stdout",
    },
    {
        # An acknowledged unofficial path is still reported, with the operator's
        # choice named in the advisory instead of "nothing has recorded".
        "name": "preflight_ban_risk_acknowledged",
        "argv": ["preflight", "--json", "--platforms", "instagram"],
        "seed": {
            "config.yaml": (
                "version: 4\n"
                "accounts:\n"
                "  instagram:\n"
                "    enabled: true\n"
                "    auth_mode: session\n"
                "    session_file: PROFILE/credentials/instagram_session.json\n"
            ),
            "credentials/instagram_session.json": "{}",
            "ban_risk_acknowledgements.json": json.dumps(
                {
                    "version": 1,
                    "acknowledgements": {
                        "instagram": {
                            "platform": "instagram",
                            "auth_mode": "session",
                            "ban_risk": "unofficial_private_api",
                            "acknowledged_at": "2026-01-01T00:00:00+0000",
                            "surface": "xpst connect instagram",
                            "operator_choice": True,
                        }
                    },
                },
                indent=2,
                sort_keys=True,
            ),
        },
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A probed, compliant file: the constraints carry the measured duration,
        # aspect and size, and every destination would publish (exit 0).
        "name": "preflight_media_probed",
        "argv": ["preflight", "--json", "PROFILE/clip.mp4"],
        "seed": {"bin/ffprobe": FFPROBE_STUB, "clip.mp4": "x" * 64},
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "compare": "stdout",
    },
    {
        # `--transform` on a compliant file: passthrough, with the reasons the
        # shipped decision tree writes.
        "name": "preflight_media_transform_passthrough",
        "argv": ["preflight", "--json", "--transform", "PROFILE/clip.mp4"],
        "seed": {
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
            "clip.mp4": "x" * 64,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "compare": "stdout",
    },
    {
        # `--transform` on a file the destinations would re-encode: transcode,
        # with the profile summary the shipped planner builds.
        "name": "preflight_media_transform_transcode",
        "argv": ["preflight", "--json", "--transform", "PROFILE/clip.mp4"],
        "seed": {
            "bin/ffprobe": FFPROBE_NONCOMPLIANT_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
            "clip.mp4": "x" * 64,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "compare": "stdout",
    },
    {
        # A file that does not exist: MEDIA_NOT_FOUND on every destination and
        # exit 1 — a plan failure, not a crash.
        "name": "preflight_media_missing",
        "argv": ["preflight", "--json", "PROFILE/nope.mp4"],
        "seed": {"bin/ffprobe": FFPROBE_STUB},
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A still image sized from its own header (no ffprobe): the image
        # envelope and the aspect rule are the ones that apply.
        "name": "preflight_media_image_header",
        "argv": ["preflight", "--json", "PROFILE/photo.png"],
        "seed": {"bin/ffprobe": FFPROBE_STUB},
        "binary": {"photo.png": PNG_HEADER_B64},
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "compare": "stdout",
    },
    {
        # Two files: a carousel, with the per-item rendition decision carried in
        # `transforms` rather than `transform`.
        "name": "preflight_media_carousel",
        "argv": ["preflight", "--json", "PROFILE/clip.mp4", "PROFILE/clip2.mp4"],
        "seed": {
            "bin/ffprobe": FFPROBE_STUB,
            "clip.mp4": "x" * 64,
            "clip2.mp4": "y" * 64,
        },
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "compare": "stdout",
    },
    {
        # A spent daily quota is an execution-time gate: it rides as a warning,
        # never as a skip, so the destination still plans to publish.
        "name": "preflight_quota_exhausted",
        "argv": ["preflight", "--json", "--platforms", "x"],
        "seed": {
            "quotas.json": json.dumps(
                {
                    "x": {
                        "platform": "x",
                        "daily_limit": 5,
                        "used_today": 5,
                        "last_reset": "",
                        "hourly_limit": None,
                        "used_this_hour": 0,
                        "last_hour_reset": "",
                    }
                }
            )
        },
        "compare": "stdout",
    },
    # ── post --dry-run ─────────────────────────────────────────────────────
    # The dry run is the first surface that composes the ported decisions into
    # the pipeline's plan/confirm, so these rows are the behaviour proof: the
    # document is byte-compared, not just its shape.
    #
    # The posting window is read off the wall clock, so every row that can carry
    # a `deferral` note pins the clock (`window_clock`): both engines read
    # `XPST_NOW_MS` (Python's `anti_bot._get_local_time`, the Rust engine's
    # `xpst_publish::now`), and the row records the instant it was captured at.
    # Without the pin the same command records the note at 03:00 and answers
    # without it at 09:00 — which is how `post_dry_run_inside_window` went red on
    # a replay at 18:03 UTC while CI (which ran inside 8-23 UTC) stayed green.
    # The note's own bytes are pinned by `crates/xpst-publish/src/window.rs`'s
    # unit tests; the rows pin the document around it.
    {
        # A fresh profile: one destination (X, the format route's default for a
        # text post), no credential, so the plan is not ready and the blocker is
        # the missing cookie file. The clock is pinned OUTSIDE the window, so the
        # queued-deferral note is part of the compared document.
        "name": "post_dry_run_text_fresh_profile",
        "argv": ["post", "--dry-run", "--json", "--text", "hello world"],
        "seed": {},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # A profile with NO destinations: every account disabled. The command
        # refuses with the canonical NO_CONNECTED_ACCOUNTS error and exits 2.
        "name": "post_dry_run_no_destinations",
        "argv": ["post", "--dry-run", "--json", "--text", "hello"],
        "seed": {"config.yaml": NOTHING_CONNECTED_CONFIG},
        "compare": "stdout",
    },
    {
        # One destination and a real media file: the ingest verdict is probed
        # through the ffprobe stub, so the envelope, the constraints and the
        # media checks are all in the document.
        "name": "post_dry_run_media_probed",
        "argv": [
            "post",
            "--dry-run",
            "--json",
            "--video",
            "PROFILE/clip.mp4",
            "--caption",
            "hello clip",
        ],
        "seed": {
            "config.yaml": POST_ONE_DESTINATION_CONFIG,
            "credentials/x_cookies.json": "{}",
            "bin/ffprobe": FFPROBE_STUB,
            "clip.mp4": "x" * 64,
        },
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # A destination whose preflight BLOCKS: the caption is past X's 280
        # characters, so the content verdict refuses it and the command exits 1.
        "name": "post_dry_run_caption_too_long",
        "argv": ["post", "--dry-run", "--json", "--text", "a" * 300],
        "seed": {},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # A requested visibility the destination's route cannot honour is a
        # REFUSAL, not a silent public post: TikTok's browser flow has no
        # privacy control, so the plan carries `refused_visibility` and the
        # command exits 1.
        "name": "post_dry_run_visibility_refused",
        "argv": [
            "post",
            "--dry-run",
            "--json",
            "--text",
            "hello",
            "--visibility",
            "private",
            "--platforms",
            "tiktok",
        ],
        "seed": {},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # A requested visibility X cannot honour is an ADVISORY (X has no
        # per-post private mode at any layer), so the post still plans and the
        # document carries `visibility_warnings`.
        "name": "post_dry_run_visibility_advisory",
        "argv": [
            "post",
            "--dry-run",
            "--json",
            "--text",
            "hello",
            "--visibility",
            "private",
        ],
        "seed": {},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # Inside the posting window there is no deferral note at all. The clock
        # is pinned to 2026-12-04T14:00Z and the zone to `Etc/GMT-14` (UTC+14),
        # so the local hour is 04:00 the NEXT day — inside 8:00-23:00 — and the
        # `deferral` key is absent rather than masked. The zone is the row's own
        # (a scenario `env` wins over the harness pin), so the branch is a
        # property of the pinned instant, not of when the capture ran.
        "name": "post_dry_run_inside_window",
        "argv": ["post", "--dry-run", "--json", "--text", "hello"],
        "seed": {},
        "env": {"TZ": "Etc/GMT-14"},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # A paused deployment REFUSES instead of queueing, and the note says so.
        # The clock is pinned OUTSIDE the window, because `_deferral_dry_run_note`
        # returns None inside it BEFORE it reads the pause reason — a capture that
        # ran at 09:00 recorded no `deferral` at all and the row proved nothing
        # about pausing. Pinned outside, the document carries the paused shape
        # (`paused: true`, `deferred_would_apply: false`, `reason: posting_paused`).
        "name": "post_dry_run_paused",
        "argv": ["post", "--dry-run", "--json", "--text", "hello"],
        "seed": {},
        "env": {"XPST_POSTING_PAUSED": "1"},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # `--now` suppresses the deferral note entirely.
        "name": "post_dry_run_now_flag",
        "argv": ["post", "--dry-run", "--json", "--text", "hello", "--now"],
        "seed": {},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # A malformed invocation is Click's usage error: exit 2, empty stdout,
        # the three-line sentence on stderr.
        # The config is seeded so the first-run `Created default config at …`
        # INFO line (which Rich wraps mid-path at COLUMNS=80) does not land in
        # the compared stderr; the usage error is the subject.
        "name": "post_dry_run_nothing_to_post",
        "argv": ["post", "--dry-run", "--json"],
        "seed": {"config.yaml": NOTHING_CONNECTED_CONFIG},
        "compare": "text",
        "allow_nonzero": True,
    },
    {
        # `--shorts` and `--long` are mutually exclusive.
        "name": "post_dry_run_shorts_and_long",
        "argv": ["post", "--dry-run", "--json", "--text", "hello", "--shorts", "--long"],
        "seed": {"config.yaml": NOTHING_CONNECTED_CONFIG},
        "compare": "text",
        "allow_nonzero": True,
    },
    {
        # A per-destination caption rides the request, so the copy that is
        # validated is the copy that is sent.
        "name": "post_dry_run_caption_for",
        "argv": [
            "post",
            "--dry-run",
            "--json",
            "--text",
            "hello",
            "--caption-for",
            "x=short copy",
        ],
        "seed": {},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # `--all` is explicit, and the plan reports `target_source: all`.
        "name": "post_dry_run_all",
        "argv": ["post", "--dry-run", "--json", "--text", "hello", "--all"],
        "seed": {},
        "window_clock": True,
        "compare": "stdout",
    },
    {
        # A content type the destination cannot publish is refused before
        # anything is uploaded.
        "name": "post_dry_run_text_to_youtube",
        "argv": [
            "post",
            "--dry-run",
            "--json",
            "--text",
            "hello",
            "--platforms",
            "youtube",
        ],
        "seed": {},
        "window_clock": True,
        "compare": "stdout",
    },
    # ── verify-media ───────────────────────────────────────────────────────
    {
        # `-p all` is the enabled destinations (youtube/x/instagram/tiktok on a
        # fresh profile), each verified against its own ingest spec. The probe
        # document is ffprobe's, so the row pins the raw key order too.
        "name": "verify_media_pristine",
        "argv": ["verify-media", "--json", "PROFILE/clip.mp4"],
        "seed": {"bin/ffprobe": FFPROBE_STUB, "clip.mp4": "x" * 64},
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "compare": "stdout",
    },
    {
        # `--plan` adds the whole `PostPlanResult.to_dict()` document and the
        # per-destination transform plans.
        "name": "verify_media_plan",
        "argv": ["verify-media", "--json", "--plan", "PROFILE/clip.mp4"],
        "seed": {
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
            "clip.mp4": "x" * 64,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "compare": "stdout",
    },
    {
        # An explicit `-p <disabled>` still verifies, and says the destination is
        # switched off. Threads also needs a public URL, so the row exits 1.
        "name": "verify_media_platform_disabled",
        "argv": ["verify-media", "--json", "-p", "threads", "PROFILE/clip.mp4"],
        "seed": {"bin/ffprobe": FFPROBE_STUB, "clip.mp4": "x" * 64},
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A container the destination rejects: one hard error, exit 1.
        "name": "verify_media_container_error",
        "argv": ["verify-media", "--json", "-p", "youtube", "PROFILE/clip.mkv"],
        "seed": {"bin/ffprobe": FFPROBE_STUB, "clip.mkv": "x" * 64},
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A still image at a destination that publishes images: the modality
        # split runs the image rules (header read, aspect, size), never the
        # video ones.
        "name": "verify_media_image",
        "argv": ["verify-media", "--json", "-p", "instagram", "PROFILE/pic.png"],
        "seed": {"bin/ffprobe": FFPROBE_STUB},
        "binary": {"pic.png": PNG_HEADER_B64},
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # The loudness check: `verify-media` defaults `check_loudness` on, and
        # the measurement is the ffmpeg `loudnorm` analysis pass.
        "name": "verify_media_loudness",
        "argv": ["verify-media", "--json", "-p", "youtube", "PROFILE/clip.mp4"],
        "seed": {
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_LOUDNESS_STUB,
            "clip.mp4": "x" * 64,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "compare": "stdout",
    },
    {
        # `click.Path(exists=True)` refuses before the command body runs: a
        # usage error on stderr, exit 2, nothing on stdout.
        "name": "verify_media_missing_file",
        "argv": ["verify-media", "--json", "PROFILE/nope.mp4"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # No `--json` flag: the payload is automatic on a non-TTY, so this row
        # pins the auto-JSON rule rather than the text renderer (which is a
        # recorded divergence — plain lines, no Rich colour).
        "name": "verify_media_auto_json",
        "argv": ["verify-media", "-p", "youtube", "PROFILE/clip.mp4"],
        "seed": {"bin/ffprobe": FFPROBE_STUB, "clip.mp4": "x" * 64},
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "compare": "stdout",
    },
    # ── schedule add ───────────────────────────────────────────────────────
    {
        # The entry document and the written store. `id`, `operation_id`,
        # `idempotency_key` and `created_at` are random/wall-clock, so those four
        # values are substituted in both the payload and the file; every other
        # byte (key order, `json.dump(indent=2)` separators) is compared.
        "name": "schedule_add_basic",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4",
            "--caption", "hello world",
            "--at", "2026-06-08 10:00",
            "--json",
        ],
        "seed": {"bin/ffprobe": FFPROBE_STUB, "clip.mp4": "x" * 64},
        "executable": ["bin/ffprobe"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "TZ": "America/Denver",
        },
        "mask": ["id", "operation_id", "idempotency_key", "created_at"],
        "mask_file_keys": ["id", "operation_id", "idempotency_key", "created_at"],
        "files": ["schedule.json"],
        "compare": "json",
    },
    {
        # `--dry-run` validates and prints without writing: no `schedule.json`.
        "name": "schedule_add_dry_run",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4",
            "--caption", "hello",
            "--at", "2026-06-08T10:00:00",
            "--dry-run",
            "--json",
        ],
        "seed": {"bin/ffprobe": FFPROBE_STUB, "clip.mp4": "x" * 64},
        "executable": ["bin/ffprobe"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "TZ": "America/Denver",
        },
        "compare": "stdout",
    },
    {
        # A text-only entry: no media path, `content_type: text`, and the route
        # resolved from an explicit `-p`.
        "name": "schedule_add_text",
        "argv": [
            "schedule", "add", "--text",
            "--caption", "a text post",
            "--at", "2026-06-08 10:00",
            "-p", "x",
            "--json",
        ],
        "seed": {},
        "env": {"TZ": "America/Denver"},
        "mask": ["id", "operation_id", "idempotency_key", "created_at"],
        "mask_file_keys": ["id", "operation_id", "idempotency_key", "created_at"],
        "files": ["schedule.json"],
        "compare": "json",
    },
    {
        # Per-destination captions and a repeat rule, persisted with the entry.
        "name": "schedule_add_caption_for_repeat",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4",
            "--caption", "hello",
            "--caption-for", "x=short",
            "--caption-for", "youtube=long copy",
            "--at", "2026-06-08 10:00",
            "--repeat", "daily",
            "--json",
        ],
        "seed": {"bin/ffprobe": FFPROBE_STUB, "clip.mp4": "x" * 64},
        "executable": ["bin/ffprobe"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "TZ": "America/Denver",
        },
        "mask": ["id", "operation_id", "idempotency_key", "created_at"],
        "mask_file_keys": ["id", "operation_id", "idempotency_key", "created_at"],
        "files": ["schedule.json"],
        "compare": "json",
    },
    {
        # Appending to an existing store: the new entry lands after the old one,
        # and the old entry keeps its own key order.
        "name": "schedule_add_append",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4",
            "--caption", "second",
            "--at", "2026-07-01 09:30",
            "--json",
        ],
        "seed": {
            "bin/ffprobe": FFPROBE_STUB,
            "clip.mp4": "x" * 64,
            "schedule.json": json.dumps(SCHEDULE_ENTRIES[:1]),
        },
        "executable": ["bin/ffprobe"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "TZ": "America/Denver",
        },
        "mask": ["id", "operation_id", "idempotency_key", "created_at"],
        "mask_file_keys": ["id", "operation_id", "idempotency_key", "created_at"],
        "files": ["schedule.json"],
        "compare": "json",
    },
    {
        # `--text` plus a FILE is a usage error (exit 2).
        "name": "schedule_add_invalid_text_entry",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4", "--text",
            "--caption", "hi",
            "--at", "2026-06-08 10:00",
            "--json",
        ],
        "seed": {"clip.mp4": "x" * 64},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A missing FILE is a general error (exit 1), not a usage error.
        "name": "schedule_add_file_not_found",
        "argv": [
            "schedule", "add", "PROFILE/nope.mp4",
            "--caption", "hi",
            "--at", "2026-06-08 10:00",
            "--json",
        ],
        "seed": {},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A caption past `MAX_CAPTION_LENGTH` fails fast with the two numbers.
        "name": "schedule_add_caption_too_long",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4",
            "--caption", "a" * 100_001,
            "--at", "2026-06-08 10:00",
            "--json",
        ],
        "seed": {"clip.mp4": "x" * 64},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A malformed `--caption-for` is a usage error (exit 2).
        "name": "schedule_add_invalid_caption_for",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4",
            "--caption", "hi",
            "--caption-for", "nope",
            "--at", "2026-06-08 10:00",
            "--json",
        ],
        "seed": {"clip.mp4": "x" * 64},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # An unparseable `--at` is a usage error (exit 2).
        "name": "schedule_add_invalid_date",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4",
            "--caption", "hi",
            "--at", "nope",
            "--json",
        ],
        "seed": {"clip.mp4": "x" * 64},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # A destination that would not publish the entry: the refusal carries the
        # whole route plan, so the caller can see why.
        "name": "schedule_add_no_destinations",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4",
            "--caption", "hi",
            "--at", "2026-06-08 10:00",
            "-p", "bluesky",
            "--json",
        ],
        "seed": {"bin/ffprobe": FFPROBE_STUB, "clip.mp4": "x" * 64},
        "executable": ["bin/ffprobe"],
        "env": {"XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe"},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # `-p ,` parses to no usable names: Python prints this to stdout even
        # under `--json`, so the row is a text row.
        "name": "schedule_add_invalid_platforms",
        "argv": [
            "schedule", "add", "PROFILE/clip.mp4",
            "--caption", "hi",
            "--at", "2026-06-08 10:00",
            "-p", ",",
            "--json",
        ],
        "seed": {"clip.mp4": "x" * 64},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    # ── schedule install ───────────────────────────────────────────────────
    #
    # The Linux branch is the only one this host can run. `crontab` is a
    # stand-in on PATH, so the written table is a property of the fixture; it
    # normalises the engine's own binary path to `<ENGINE>`, which is the one
    # token that differs between the two installs.
    {
        # A prior xPST marker/command pair is replaced, and the unrelated entry
        # above it survives.
        "name": "schedule_install_basic",
        "argv": ["schedule", "install", "--json"],
        "seed": {
            "bin/crontab": CRONTAB_STUB,
            "crontab.txt": (
                "# existing\n"
                "0 3 * * * /usr/bin/backup\n"
                "# xPST serve supervisor\n"
                "*/15 * * * * /old/xpst serve >> /old/cron.log 2>&1\n"
            ),
        },
        "executable": ["bin/crontab"],
        "env": {
            "XPST_CRONTAB_STORE": "PROFILE/crontab.txt",
            "PATH": "PROFILE/bin:/usr/bin:/bin",
        },
        "files": ["crontab.txt"],
        "compare": "json",
    },
    {
        # A fresh account: `crontab -l` fails, so the table starts empty and the
        # interval is the one the caller asked for.
        "name": "schedule_install_interval",
        "argv": ["schedule", "install", "--interval", "5", "--json"],
        "seed": {"bin/crontab": CRONTAB_STUB},
        "executable": ["bin/crontab"],
        "env": {
            "XPST_CRONTAB_STORE": "PROFILE/crontab.txt",
            "PATH": "PROFILE/bin:/usr/bin:/bin",
        },
        "files": ["crontab.txt"],
        "compare": "json",
    },
    {
        # `--remove` filters the pair out and writes the survivors back.
        "name": "schedule_install_remove",
        "argv": ["schedule", "install", "--remove", "--json"],
        "seed": {
            "bin/crontab": CRONTAB_STUB,
            "crontab.txt": (
                "# existing\n"
                "0 3 * * * /usr/bin/backup\n"
                "# xPST serve supervisor\n"
                "*/15 * * * * /old/xpst serve >> /old/cron.log 2>&1\n"
            ),
        },
        "executable": ["bin/crontab"],
        "env": {
            "XPST_CRONTAB_STORE": "PROFILE/crontab.txt",
            "PATH": "PROFILE/bin:/usr/bin:/bin",
        },
        "files": ["crontab.txt"],
        "compare": "json",
    },
    {
        # Nothing installed: the answer is a message, not a failure.
        "name": "schedule_install_remove_empty",
        "argv": ["schedule", "install", "--remove", "--json"],
        "seed": {"bin/crontab": CRONTAB_STUB},
        "executable": ["bin/crontab"],
        "env": {
            "XPST_CRONTAB_STORE": "PROFILE/crontab.txt",
            "PATH": "PROFILE/bin:/usr/bin:/bin",
        },
        "compare": "json",
    },
    {
        # No `crontab` on PATH: Python raises `RuntimeError` (traceback, exit 1)
        # and the Rust engine prints the same message and exits 1. Only the exit
        # code is compared — the frames name Python files.
        "name": "schedule_install_no_crontab",
        "argv": ["schedule", "install", "--json"],
        "seed": {"bin/.keep": ""},
        "env": {"PATH": "PROFILE/bin"},
        "allow_nonzero": True,
        "compare": "exit",
    },
    {
        # Text mode is Rich's coloured output in Python and plain lines here
        # (recorded deviation); the exit code is the contract.
        "name": "schedule_install_text",
        "argv": ["schedule", "install"],
        "seed": {"bin/crontab": CRONTAB_STUB},
        "executable": ["bin/crontab"],
        "env": {
            "XPST_CRONTAB_STORE": "PROFILE/crontab.txt",
            "PATH": "PROFILE/bin:/usr/bin:/bin",
        },
        "compare": "exit",
    },
    # ── plugins ────────────────────────────────────────────────────────────
    #
    # `~/.xpst/plugins` is resolved from HOME, so these rows pin HOME to the
    # scratch profile (`config_dir`). The inventory itself is Python code: the
    # Rust engine asks an interpreter, and the fixture's stand-in answers with
    # the rows the shipped `PluginManager` produced for the same seeded files
    # (`plugin_probe` records them into `bin/plugins.json`).
    {
        # A fresh profile: `discover()` creates the directory and reports none.
        "name": "plugins_list_empty",
        "argv": ["plugins", "list", "--json"],
        "seed": {},
        "config_dir": ".xpst",
        "compare": "json",
    },
    {
        # Two loadable plugins (one uploader with config options, one source)
        # and one that raises at import: the broken file is skipped, not fatal.
        "name": "plugins_list_seeded",
        "argv": ["plugins", "list", "--json"],
        "seed": {
            ".xpst/plugins/alpha.py": PLUGIN_ALPHA,
            ".xpst/plugins/beta.py": PLUGIN_BETA,
            ".xpst/plugins/broken.py": PLUGIN_BROKEN,
            "bin/pyprobe": PLUGIN_PROBE_STUB,
        },
        "executable": ["bin/pyprobe"],
        "env": {"XPST_PYTHON": "PROFILE/bin/pyprobe"},
        "config_dir": ".xpst",
        "plugin_probe": True,
        "compare": "json",
    },
    {
        # The generated markdown, carried in the payload. The `Auto-generated
        # on` stamp is the wall clock, so its value is masked and the prefix
        # (the key) is still compared.
        "name": "plugins_docs_seeded",
        "argv": ["plugins", "docs", "--json"],
        "seed": {
            ".xpst/plugins/alpha.py": PLUGIN_ALPHA,
            ".xpst/plugins/beta.py": PLUGIN_BETA,
            ".xpst/plugins/broken.py": PLUGIN_BROKEN,
            "bin/pyprobe": PLUGIN_PROBE_STUB,
        },
        "executable": ["bin/pyprobe"],
        "env": {"XPST_PYTHON": "PROFILE/bin/pyprobe"},
        "config_dir": ".xpst",
        "plugin_probe": True,
        "mask_lines": ["Auto-generated on "],
        "compare": "json",
    },
    {
        # `--output` writes the same document to a file and reports the path.
        "name": "plugins_docs_output",
        "argv": ["plugins", "docs", "--output", "PROFILE/plugins.md", "--json"],
        "seed": {
            ".xpst/plugins/alpha.py": PLUGIN_ALPHA,
            ".xpst/plugins/beta.py": PLUGIN_BETA,
            "bin/pyprobe": PLUGIN_PROBE_STUB,
        },
        "executable": ["bin/pyprobe"],
        "env": {"XPST_PYTHON": "PROFILE/bin/pyprobe"},
        "config_dir": ".xpst",
        "plugin_probe": True,
        "mask_lines": ["Auto-generated on "],
        "files": ["plugins.md"],
        "compare": "json",
    },
    {
        # No plugins installed: a message, not an empty document.
        "name": "plugins_docs_empty",
        "argv": ["plugins", "docs", "--json"],
        "seed": {},
        "config_dir": ".xpst",
        "compare": "json",
    },
    # ── analytics export ───────────────────────────────────────────────────
    #
    # The export is local: post ids come from `state.json`, and the metric
    # collectors are not ported, so the payload is the one a credential-less
    # profile gets (empty metric maps, `collection_status.status: ok`). The
    # platforms are TikTok and Threads because their collectors return `[]`
    # before importing anything optional, which is what makes the row a
    # property of the engine rather than of the interpreter's installed extras.
    {
        # The JSON document: key order, `json.dump(indent=2, ensure_ascii=False)`
        # separators, and the first-run `config.yaml` the loader materializes.
        "name": "analytics_export_json",
        "argv": ["analytics", "export", "--output", "PROFILE/out.json", "--json"],
        "seed": {
            "state.json": json.dumps(
                {
                    "posted_videos": {
                        "vid-1": {
                            "posted_to": {
                                "tiktok": {"id": "tt-1"},
                                "threads": {"id": "th-1"},
                            }
                        }
                    }
                }
            )
        },
        "env": {"HOME": "PROFILE"},
        "mask_lines": ['  "exported_at": '],
        "files": ["out.json", "config.yaml"],
        "compare": "json",
    },
    {
        # CSV: a UTF-8 BOM and `\r\n` terminators, which is what `csv.writer`
        # with `newline=""` produces.
        "name": "analytics_export_csv",
        "argv": [
            "analytics", "export", "--format", "csv",
            "--output", "PROFILE/out.csv", "--json",
        ],
        "seed": {
            "state.json": json.dumps(
                {"posted_videos": {"vid-1": {"posted_to": {"tiktok": {"id": "tt-1"}}}}}
            )
        },
        "env": {"HOME": "PROFILE"},
        "files": ["out.csv"],
        "compare": "json",
    },
    {
        # `--platforms` filters the discovered ids, so only the named platform
        # appears in the document.
        "name": "analytics_export_platforms",
        "argv": [
            "analytics", "export", "--platforms", "tiktok",
            "--output", "PROFILE/out.json", "--json",
        ],
        "seed": {
            "state.json": json.dumps(
                {
                    "posted_videos": {
                        "vid-1": {
                            "posted_to": {
                                "tiktok": {"id": "tt-1"},
                                "threads": {"id": "th-1"},
                            }
                        }
                    }
                }
            )
        },
        "env": {"HOME": "PROFILE"},
        "mask_lines": ['  "exported_at": '],
        "files": ["out.json"],
        "compare": "json",
    },
    {
        # A legacy `post_id` is read as the id, and an unknown platform is
        # appended after the five the collector knows.
        "name": "analytics_export_legacy_ids",
        "argv": ["analytics", "export", "--output", "PROFILE/out.json", "--json"],
        "seed": {
            "state.json": json.dumps(
                {
                    "posted_videos": {
                        "vid-1": {
                            "posted_to": {
                                "x": {"post_id": "legacy-1"},
                                "messenger": {"id": "m-1"},
                                "youtube": {"id": ""},
                            }
                        }
                    }
                }
            )
        },
        "env": {"HOME": "PROFILE"},
        "mask_lines": ['  "exported_at": '],
        "files": ["out.json"],
        "compare": "json",
    },
    {
        # Nothing in `state.json`: the refusal is a payload, and the exit code
        # is 0 (Python returns rather than raising).
        "name": "analytics_export_no_posts",
        "argv": ["analytics", "export", "--output", "PROFILE/out.json", "--json"],
        "seed": {},
        "env": {"HOME": "PROFILE"},
        "compare": "json",
    },
    {
        # Text mode is Rich's coloured output in Python and plain lines here
        # (recorded deviation); the exit code is the contract.
        "name": "analytics_export_text",
        "argv": ["analytics", "export", "--output", "PROFILE/out.json"],
        "seed": {
            "state.json": json.dumps(
                {"posted_videos": {"vid-1": {"posted_to": {"tiktok": {"id": "tt-1"}}}}}
            )
        },
        "env": {"HOME": "PROFILE"},
        "compare": "exit",
    },
    {
        # The support bundle. The ZIP is observed by entry, not by container
        # bytes: the container is a property of the compressor (Python deflates,
        # the Rust writer stores), while the entries are the document.
        "name": "diagnostics_basic",
        "argv": ["diagnostics", "--json", "--output", "PROFILE/bundle.zip"],
        "seed": {
            ".xpst/state.json": json.dumps(
                {
                    "version": 2,
                    "posted_videos": {"vid-1": {"posted_to": {"youtube": {"id": "yt-1"}}}},
                    "failed_posts": {},
                    "dead_letter_queue": [],
                    "health": {"total_processed": 1, "platforms": {}},
                }
            ),
            ".xpst/logs/xpst.log": (
                "2026-11-24 01:00:00 INFO starting with token=abc123\n"
                "2026-11-24 01:00:01 INFO wrote /home/alice/.xpst/state.json\n"
                "2026-11-24 01:00:02 WARNING session: 'xyz' expired\n"
            ),
            # The bundle's `readiness` section carries the two helper probes,
            # and both are properties of the MACHINE, not of the engine:
            # `yt-dlp` is unpinned in `pyproject.toml` (`>=2025.1.1`) and
            # resolved from `XPST_YTDLP_PATH` → `PATH` → the venv → the
            # installer dirs, and `ffmpeg`'s version is whatever the distro
            # ships. Without a stub the fixture recorded the capture box's
            # `2026.12.06` / `n9.0.1-…` and every other machine (and every CI
            # runner) diverged on the `yt_dlp` and `helper_tools` rows. The
            # stubs pin both to a fixed version on BOTH engines — the same
            # block the `health` rows already carry.
            "bin/ffmpeg": "#!/bin/sh\necho 'ffmpeg version 9.9.9-static Copyright (c) the FFmpeg developers'\n",
            "bin/ffprobe": "#!/bin/sh\necho 'ffprobe version 9.9.9-static Copyright (c) the FFmpeg developers'\n",
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/ffmpeg", "bin/ffprobe", "bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "config_dir": ".xpst",
        "mask": ["generated_at"],
        "mask_sections": ["system", "dependencies", "updates"],
        "mask_checks": ["python"],
        "files_zip": ["bundle.zip"],
        "compare": "json",
    },
    {
        # `--log-lines` bounds the redacted tail.
        "name": "diagnostics_log_lines",
        "argv": [
            "diagnostics", "--json", "--output", "PROFILE/bundle.zip", "--log-lines", "1",
        ],
        "seed": {
            ".xpst/state.json": json.dumps({"version": 2, "posted_videos": {}}),
            ".xpst/logs/xpst.log": (
                "2026-11-24 01:00:00 INFO first\n"
                "2026-11-24 01:00:01 INFO second\n"
            ),
            # Same machine-dependent helper probes as `diagnostics_basic`.
            "bin/ffmpeg": "#!/bin/sh\necho 'ffmpeg version 9.9.9-static Copyright (c) the FFmpeg developers'\n",
            "bin/ffprobe": "#!/bin/sh\necho 'ffprobe version 9.9.9-static Copyright (c) the FFmpeg developers'\n",
            "bin/yt-dlp": "#!/bin/sh\necho 2026.01.01\n",
        },
        "executable": ["bin/ffmpeg", "bin/ffprobe", "bin/yt-dlp"],
        "env": {
            "HOME": "PROFILE",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
        },
        "config_dir": ".xpst",
        "mask": ["generated_at"],
        "mask_sections": ["system", "dependencies", "updates"],
        "mask_checks": ["python"],
        "files_zip": ["bundle.zip"],
        "compare": "json",
    },
    {
        # No `--output`: the bundle lands in `<config_dir>/diagnostics/` with a
        # wall-clock name, so only the payload shape is compared.
        "name": "diagnostics_default_output",
        "argv": ["diagnostics", "--json"],
        "seed": {".xpst/state.json": json.dumps({"version": 2, "posted_videos": {}})},
        "config_dir": ".xpst",
        "mask": ["output"],
        "compare": "json",
    },
    # ── transcript ──────────────────────────────────────────────────────────
    # `Workspace.resolve("default")` reads `XPST_HOME`, which the harness does
    # not pin for other rows; these scenarios pin it to the scratch profile so
    # the transcripts directory is the fixture's, not the operator's.
    {
        "name": "transcript_direct_id",
        "argv": ["transcript", "vid-a", "--json"],
        "seed": {
            "knowledge/default/transcripts/vid-a.json": json.dumps(
                {
                    "content_hash": "vid-a",
                    "text": "hello wörld — a transcript",
                    "segments": [
                        {"start": 0.0, "end": 1.5, "text": "hello"},
                        {"start": 1.5, "end": 3.0, "text": "wörld"},
                    ],
                },
                ensure_ascii=False,
            )
        },
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        # The second lookup: `content:<id>.json`.
        "name": "transcript_content_hash",
        "argv": ["transcript", "hash-b", "--json"],
        "seed": {
            "knowledge/default/transcripts/content:hash-b.json": json.dumps(
                {"content_hash": "content:hash-b", "text": "second", "segments": []}
            )
        },
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        # The third lookup: the first file whose NAME CONTAINS the id.
        "name": "transcript_substring_match",
        "argv": ["transcript", "zzz", "--json"],
        "seed": {
            "knowledge/default/transcripts/aaa-zzz-bbb.json": json.dumps(
                {"content_hash": "aaa-zzz-bbb", "text": "found by substring", "segments": []}
            )
        },
        "env": {"XPST_HOME": "PROFILE"},
        "compare": "stdout",
    },
    {
        # A miss is a payload plus exit 1, not an error result.
        "name": "transcript_missing",
        "argv": ["transcript", "nope", "--json"],
        "seed": {},
        "env": {"XPST_HOME": "PROFILE"},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # Python raises an uncaught ValueError out of `get_transcript()`: empty
        # stdout, exit 1, traceback on stderr. The Rust engine reproduces the
        # empty stdout and exit 1; the stderr text is the ledger's standing
        # divergence (the exception line instead of the frames), so the row
        # pins the observable contract and the note carries the difference.
        "name": "transcript_invalid_id",
        "argv": ["transcript", "bad/id", "--json"],
        "seed": {},
        "env": {"XPST_HOME": "PROFILE"},
        "allow_nonzero": True,
        "compare": "stdout",
    },
    # ── disconnect ──────────────────────────────────────────────────────────
    # `config_dir: ".xpst"` pins `HOME` to the scratch profile, so the config
    # `save()` writes carries the profile as its `home` (normalized to
    # `<PROFILE>`) instead of the operator's real home directory.
    {
        # The destructive-action guard: no `--yes` in a non-TTY answers
        # CONFIRMATION_REQUIRED and touches nothing.
        "name": "disconnect_refused_without_yes",
        "argv": ["disconnect", "x", "--json"],
        "seed": {".xpst/credentials/x_cookies.json": json.dumps({"guest_id": "1"})},
        "config_dir": ".xpst",
        "allow_nonzero": True,
        "compare": "stdout",
    },
    {
        # `--yes` removes the library-native file and the `sessions/*` artifact,
        # flips `enabled` and rewrites the whole config from the model.
        "name": "disconnect_removes_credentials",
        "argv": ["disconnect", "x", "--yes", "--json"],
        "seed": {
            ".xpst/credentials/x_cookies.json": json.dumps({"guest_id": "1"}),
            ".xpst/sessions/x-parity.json": json.dumps({}),
        },
        "config_dir": ".xpst",
        "files": [".xpst/config.yaml"],
        # Python's `CredentialStore.__init__` derives the fallback Fernet key, so
        # constructing the store writes the per-install material even when the
        # platform has nothing in the encrypted store. The bytes are random by
        # design; presence, length and mode are the contract.
        "files_present": [
            ".xpst/credentials/.fallback_secret",
            ".xpst/credentials/.fallback_salt",
        ],
        "compare": "stdout",
    },
    {
        # Nothing stored: the payload reports an empty `removed` list and the
        # config is still written (Python calls `save()` unconditionally).
        "name": "disconnect_nothing_stored",
        "argv": ["disconnect", "youtube", "--yes", "--json"],
        "seed": {},
        "config_dir": ".xpst",
        "files": [".xpst/config.yaml"],
        "files_present": [
            ".xpst/credentials/.fallback_secret",
            ".xpst/credentials/.fallback_salt",
        ],
        "compare": "stdout",
    },
    # ── wizard ──────────────────────────────────────────────────────────────
    # The transaction id and every stamp are the wall clock, so they are masked
    # at any depth. `steps`/`why` are the guide prose: the export fixture
    # (`tests/fixtures/wizard_export.md`) pins those bytes, and masking them here
    # keeps the row about the checklist's verdicts instead of its paragraphs.
    {
        # A fresh profile: `start` runs, the transaction is incomplete, so the
        # INTERACTIVE_REQUIRED document is appended and the exit is 3.
        "name": "wizard_agent_start",
        "argv": ["wizard", "--json"],
        "seed": {},
        "mask": [
            "transaction_id",
            "created_at",
            "updated_at",
            "started_at",
            "completed_at",
            "verified_at",
            "steps",
            "why",
        ],
        "allow_nonzero": True,
        "compare": "json",
    },
    {
        # No transaction yet: `status` answers `transaction: null` and no
        # INTERACTIVE_REQUIRED document.
        "name": "wizard_status_empty",
        "argv": ["wizard", "--status", "--json"],
        "seed": {},
        "mask": [
            "transaction_id",
            "created_at",
            "updated_at",
            "started_at",
            "completed_at",
            "verified_at",
            "steps",
            "why",
        ],
        "compare": "json",
    },
    {
        # A seeded transaction with one verified step plus a legacy
        # `wizard_state.json`: the checklist's `health`, `action` and
        # `last_wizard_status` columns are the contract.
        "name": "wizard_checklist_seeded",
        "argv": ["wizard", "--status", "--json"],
        "seed": {
            "setup_transaction.json": json.dumps(
                {
                    "schema_version": 1,
                    "transaction_id": "11111111-2222-3333-4444-555555555555",
                    "selected_role_capabilities": [
                        {"role": "source", "capability": "tiktok"},
                        {"role": "video_destination", "capability": "youtube"},
                    ],
                    "steps": [
                        {
                            "step_id": "verify_source_tiktok",
                            "role": "source",
                            "capability": "tiktok",
                            "state": "pending",
                            "human_action": None,
                            "started_at": None,
                            "completed_at": None,
                            "updated_at": "2026-01-01T00:00:00.000Z",
                            "error": None,
                        },
                        {
                            "step_id": "verify_video_destination_youtube",
                            "role": "video_destination",
                            "capability": "youtube",
                            "state": "verified",
                            "human_action": None,
                            "started_at": "2026-01-01T00:00:00.000Z",
                            "completed_at": "2026-01-01T00:00:01.000Z",
                            "updated_at": "2026-01-01T00:00:01.000Z",
                            "error": None,
                        },
                    ],
                    "created_at": "2026-01-01T00:00:00.000Z",
                    "updated_at": "2026-01-01T00:00:01.000Z",
                    "state": "in_progress",
                    "readiness": {},
                    "completion": {"complete": False, "state": "in_progress"},
                    "errors": [],
                    "pending_human_actions": [],
                    "human_actions": [],
                }
            ),
            "wizard_state.json": json.dumps(
                {"platforms": {"youtube": {"status": "done"}, "x": {"status": "failed"}}}
            ),
        },
        "mask": [
            "transaction_id",
            "created_at",
            "updated_at",
            "started_at",
            "completed_at",
            "verified_at",
            "steps",
            "why",
        ],
        "compare": "json",
    },
    {
        # `--export-md` writes the guide and answers with the path.
        "name": "wizard_export_md",
        "argv": ["wizard", "--export-md", "PROFILE/guide.md", "--json"],
        "seed": {},
        "files": ["guide.md"],
        "compare": "stdout",
    },
    {
        # `--resume` on a fresh profile starts the transaction first, then
        # resumes it; the agent envelope and the exit 3 are the contract.
        "name": "wizard_resume_fresh",
        "argv": ["wizard", "--resume", "--json"],
        "seed": {},
        "mask": WIZARD_MASK,
        "allow_nonzero": True,
        "compare": "json",
    },
    {
        # `--finish-later` is an explicit resumable state, so no
        # INTERACTIVE_REQUIRED document and exit 0.
        "name": "wizard_finish_later",
        "argv": ["wizard", "--finish-later", "--json"],
        "seed": {},
        "mask": WIZARD_MASK,
        "compare": "json",
    },
    {
        # `--reset` on a fresh profile answers a fresh transaction, exit 0.
        "name": "wizard_reset",
        "argv": ["wizard", "--reset", "--json"],
        "seed": {},
        "mask": WIZARD_MASK,
        "compare": "json",
    },
    {
        # Both transaction flags at once. They are independent Click booleans
        # with no mutual exclusion, and Python's `elif` chain gives `--resume`
        # precedence, so `--finish-later` is ignored: the answer is a plain
        # resume (`completion.state` = `in_progress`, not `finish_later`) and
        # the pending-payload envelope is still suppressed, because that
        # condition reads the raw `finish_later` flag. The persisted
        # transaction is pinned as well — that is where the precedence becomes
        # durable — with only the wall clock and the transaction id blanked, so
        # `completion.state` and `completion.reason` are byte-compared.
        "name": "wizard_resume_and_finish_later",
        "argv": ["wizard", "--resume", "--finish-later", "--json"],
        "seed": {},
        "config_dir": ".xpst",
        "mask": WIZARD_MASK,
        "mask_lines": TRANSACTION_FILE_MASK_LINES,
        "files": [".xpst/setup_transaction.json"],
        "compare": "json",
    },
    # ── setup ───────────────────────────────────────────────────────────────
    # `setup` is the canonical command `wizard` aliases. Same transaction, same
    # agent document — but no checklist, no envelope, and exit 2
    # (`EXIT_CONFIG_ERROR`) instead of 3.
    {
        "name": "setup_agent_start",
        "argv": ["setup", "--json"],
        "seed": {},
        "mask": WIZARD_MASK,
        "allow_nonzero": True,
        "compare": "json",
    },
    {
        "name": "setup_status_empty",
        "argv": ["setup", "--status", "--json"],
        "seed": {},
        "mask": WIZARD_MASK,
        "compare": "json",
    },
    {
        "name": "setup_resume_fresh",
        "argv": ["setup", "--resume", "--json"],
        "seed": {},
        "mask": WIZARD_MASK,
        "allow_nonzero": True,
        "compare": "json",
    },
    {
        "name": "setup_finish_later",
        "argv": ["setup", "--finish-later", "--json"],
        "seed": {},
        "mask": WIZARD_MASK,
        "compare": "json",
    },
    {
        "name": "setup_reset",
        "argv": ["setup", "--reset", "--json"],
        "seed": {},
        "mask": WIZARD_MASK,
        "compare": "json",
    },
    {
        # The same combination on the canonical command: `--resume` wins, so
        # the transaction stays `in_progress` and the state store is written
        # with the resume reason. See `wizard_resume_and_finish_later`.
        "name": "setup_resume_and_finish_later",
        "argv": ["setup", "--resume", "--finish-later", "--json"],
        "seed": {},
        "config_dir": ".xpst",
        "mask": WIZARD_MASK,
        "mask_lines": TRANSACTION_FILE_MASK_LINES,
        "files": [".xpst/setup_transaction.json"],
        "compare": "json",
    },
    # ── tranche 11: the six local halves ───────────────────────────────────
    {
        # `setup` start on a fresh profile: the transaction is created, the
        # non-TTY path answers INTERACTIVE_REQUIRED and exits 2. The clock and
        # the uuid4 are masked; every other byte is compared.
        "name": "setup_start_fresh",
        "argv": ["setup", "--json"],
        "seed": {},
        "mask": [
            "transaction_id",
            "created_at",
            "updated_at",
            "started_at",
            "completed_at",
            "verified_at",
        ],
        "compare": "stdout",
    },
    {
        # `--status` with no transaction: the empty envelope, no clock at all.
        "name": "setup_status_none",
        "argv": ["setup", "--status", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `--status` over a seeded transaction: the full document, including the
        # `alias` block that names `setup` as canonical.
        "name": "setup_status_seeded",
        "argv": ["setup", "--status", "--json"],
        # A transaction the loader accepts: every step carries a full
        # `human_action` mapping, which `_validate_transaction` requires (a
        # `null` there is `SetupTransactionCorrupt` and the store falls back to
        # "no transaction"). Captured from a real `setup --json` run with the
        # uuid and the four timestamps frozen.
        "seed": {
            "setup_transaction.json": json.dumps(
            {
                "completion": {
                    "complete": False,
                    "reason": "Verify at least one source and one live-ready video destination.",
                    "resumable": True,
                    "state": "in_progress"
                },
                "created_at": "2026-01-01T00:00:00.000Z",
                "errors": [],
                "human_actions": [
                    {
                        "action_id": "connect_source_tiktok",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect tiktok as source",
                        "status": "pending",
                        "url": None
                    },
                    {
                        "action_id": "connect_video_destination_youtube",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect youtube as video destination",
                        "status": "pending",
                        "url": None
                    },
                    {
                        "action_id": "connect_video_destination_x",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect x as video destination",
                        "status": "pending",
                        "url": None
                    },
                    {
                        "action_id": "connect_video_destination_instagram",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect instagram as video destination",
                        "status": "pending",
                        "url": None
                    },
                    {
                        "action_id": "connect_video_destination_threads",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect threads as video destination",
                        "status": "pending",
                        "url": None
                    }
                ],
                "pending_human_actions": [
                    {
                        "action_id": "connect_source_tiktok",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect tiktok as source",
                        "status": "pending",
                        "url": None
                    },
                    {
                        "action_id": "connect_video_destination_youtube",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect youtube as video destination",
                        "status": "pending",
                        "url": None
                    },
                    {
                        "action_id": "connect_video_destination_x",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect x as video destination",
                        "status": "pending",
                        "url": None
                    },
                    {
                        "action_id": "connect_video_destination_instagram",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect instagram as video destination",
                        "status": "pending",
                        "url": None
                    },
                    {
                        "action_id": "connect_video_destination_threads",
                        "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                        "kind": "connect",
                        "label": "Connect threads as video destination",
                        "status": "pending",
                        "url": None
                    }
                ],
                "readiness": {
                    "sources": [],
                    "state": "unverified",
                    "verified_at": None,
                    "video_destinations": []
                },
                "schema_version": 1,
                "selected_role_capabilities": [
                    {
                        "capability": "tiktok",
                        "role": "source"
                    },
                    {
                        "capability": "youtube",
                        "role": "video_destination"
                    },
                    {
                        "capability": "x",
                        "role": "video_destination"
                    },
                    {
                        "capability": "instagram",
                        "role": "video_destination"
                    },
                    {
                        "capability": "threads",
                        "role": "video_destination"
                    }
                ],
                "state": "in_progress",
                "steps": [
                    {
                        "capability": "tiktok",
                        "completed_at": None,
                        "error": None,
                        "human_action": {
                            "action_id": "connect_source_tiktok",
                            "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                            "kind": "connect",
                            "label": "Connect tiktok as source",
                            "status": "pending",
                            "url": None
                        },
                        "role": "source",
                        "started_at": None,
                        "state": "pending",
                        "step_id": "verify_source_tiktok",
                        "updated_at": "2026-01-01T00:00:00.000Z"
                    },
                    {
                        "capability": "youtube",
                        "completed_at": None,
                        "error": None,
                        "human_action": {
                            "action_id": "connect_video_destination_youtube",
                            "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                            "kind": "connect",
                            "label": "Connect youtube as video destination",
                            "status": "pending",
                            "url": None
                        },
                        "role": "video_destination",
                        "started_at": None,
                        "state": "pending",
                        "step_id": "verify_video_destination_youtube",
                        "updated_at": "2026-01-01T00:00:00.000Z"
                    },
                    {
                        "capability": "x",
                        "completed_at": None,
                        "error": None,
                        "human_action": {
                            "action_id": "connect_video_destination_x",
                            "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                            "kind": "connect",
                            "label": "Connect x as video destination",
                            "status": "pending",
                            "url": None
                        },
                        "role": "video_destination",
                        "started_at": None,
                        "state": "pending",
                        "step_id": "verify_video_destination_x",
                        "updated_at": "2026-01-01T00:00:00.000Z"
                    },
                    {
                        "capability": "instagram",
                        "completed_at": None,
                        "error": None,
                        "human_action": {
                            "action_id": "connect_video_destination_instagram",
                            "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                            "kind": "connect",
                            "label": "Connect instagram as video destination",
                            "status": "pending",
                            "url": None
                        },
                        "role": "video_destination",
                        "started_at": None,
                        "state": "pending",
                        "step_id": "verify_video_destination_instagram",
                        "updated_at": "2026-01-01T00:00:00.000Z"
                    },
                    {
                        "capability": "threads",
                        "completed_at": None,
                        "error": None,
                        "human_action": {
                            "action_id": "connect_video_destination_threads",
                            "instructions": "Complete the provider's human approval, then resume this setup transaction.",
                            "kind": "connect",
                            "label": "Connect threads as video destination",
                            "status": "pending",
                            "url": None
                        },
                        "role": "video_destination",
                        "started_at": None,
                        "state": "pending",
                        "step_id": "verify_video_destination_threads",
                        "updated_at": "2026-01-01T00:00:00.000Z"
                    }
                ],
                "transaction_id": "11111111-2222-4333-4444-555555555555",
                "updated_at": "2026-01-01T00:00:00.000Z"
            }
            )
        },
        "compare": "stdout",
    },
    {
        # `--resume` on a fresh profile starts the transaction first, then
        # resumes it — the pending payload and exit 2.
        "name": "setup_resume_fresh_stdout",
        "argv": ["setup", "--resume", "--json"],
        "seed": {},
        "mask": [
            "transaction_id",
            "created_at",
            "updated_at",
            "started_at",
            "completed_at",
            "verified_at",
        ],
        "compare": "stdout",
    },
    {
        # `--finish-later` records the deferred state and does NOT add the
        # INTERACTIVE_REQUIRED error, so it exits 0.
        "name": "setup_finish_later_stdout",
        "argv": ["setup", "--finish-later", "--json"],
        "seed": {},
        "mask": [
            "transaction_id",
            "created_at",
            "updated_at",
            "started_at",
            "completed_at",
            "verified_at",
        ],
        "compare": "stdout",
    },
    {
        # `--reset` with no active transaction answers the reset document.
        "name": "setup_reset_stdout",
        "argv": ["setup", "--reset", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `auth api-token` reads the stored token: no clock, no randomness.
        "name": "auth_api_token_existing",
        "argv": ["auth", "api-token", "--json"],
        "seed": {},
        "credential": {"dashboard_api_token": "fixture-dashboard-token"},
        "compare": "stdout",
    },
    {
        # `--rotate` generates a fresh token; only that value is masked.
        "name": "auth_api_token_rotate",
        "argv": ["auth", "api-token", "--rotate", "--json"],
        "seed": {},
        "credential": {"dashboard_api_token": "fixture-dashboard-token"},
        "mask": ["api_token"],
        "compare": "stdout",
    },
    {
        # An unknown platform is a local branch: plain text on stdout even under
        # `--json`, exit 2.
        "name": "auth_unknown_platform",
        "argv": ["auth", "bogus", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `connect --guide` for YouTube: the richer payload with the three
        # constants that are not in the captured guide table.
        "name": "connect_guide_youtube",
        "argv": ["connect", "youtube", "--guide", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `connect --guide` for another platform: the plain payload.
        "name": "connect_guide_instagram",
        "argv": ["connect", "instagram", "--guide", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `connect --dry-run` with no platform plans every guide platform, in
        # `GUIDE_PLATFORMS` order.
        "name": "connect_dry_run_all",
        "argv": ["connect", "--dry-run", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `connect --dry-run <platform>` plans one.
        "name": "connect_dry_run_one",
        "argv": ["connect", "tiktok", "--dry-run", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # A non-TTY `connect` without `--test` refuses instead of prompting.
        "name": "connect_non_tty_refusal",
        "argv": ["connect", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `update --components` without `--check`: the offline inventory. The
        # helper rows are pinned to seeded stand-ins; `packages` describes the
        # Python installation (masked) and the engine's own version string is
        # masked by value.
        "name": "update_components",
        "argv": ["update", "--components", "--json"],
        "seed": {
            "bin/yt-dlp": YTDLP_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "mask_stdout_keys": ["packages"],
        "mask_engine_version": True,
        "compare": "stdout",
    },
    {
        # `followers` on a fresh profile: the empty report.
        "name": "followers_empty",
        "argv": ["followers", "--json"],
        "seed": {},
        "compare": "stdout",
    },
    {
        # `followers` over a seeded ledger: sorted platforms, growth against the
        # oldest of the last seven snapshots, and the total.
        "name": "followers_with_snapshots",
        "argv": ["followers", "--json"],
        "seed": {},
        "sqlite": {
            "analytics.db": [
                "CREATE TABLE IF NOT EXISTS follower_snapshots ("
                "platform TEXT NOT NULL, count INTEGER NOT NULL, "
                "captured_at TEXT NOT NULL, PRIMARY KEY (platform, captured_at))",
                "INSERT INTO follower_snapshots VALUES "
                "('youtube', 100, '2026-01-01T00:00:00+00:00')",
                "INSERT INTO follower_snapshots VALUES "
                "('youtube', 130, '2026-01-02T00:00:00+00:00')",
                "INSERT INTO follower_snapshots VALUES "
                "('x', 40, '2026-01-01T00:00:00+00:00')",
            ]
        },
        "compare": "stdout",
    },
    {
        # `media fetch` with both binaries already resolved: nothing is
        # downloaded, and the progress lines plus the payload are compared.
        "name": "media_fetch_resolved",
        "argv": ["media", "fetch", "--json"],
        "seed": {"bin/ffmpeg": FFMPEG_STUB, "bin/ffprobe": FFPROBE_STUB},
        "executable": ["bin/ffmpeg", "bin/ffprobe"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "COLUMNS": "200",
        },
        "compare": "stdout",
    },
    {
        # `--binary` selects and orders the rows.
        "name": "media_fetch_one_binary",
        "argv": ["media", "fetch", "--binary", "ffmpeg", "--json"],
        "seed": {"bin/ffmpeg": FFMPEG_STUB},
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1", "COLUMNS": "200"},
        "compare": "stdout",
    },
    # ── the batch commands (tranche 7) ────────────────────────────────────
    #
    # `run`, `watch`, `schedule run`, `backfill` and `failures retry` are the
    # commands that compose a `PostRequest` and call the publish path once per
    # candidate. Their parity surface is the payload each one prints, plus the
    # four policies the design names: the pidfile guard, the interval policy,
    # `get_due()`'s selection order and the failure-target resolution.
    #
    # `run` and `watch` reach the network probe (`check_network`), so those rows
    # set `network_probe` — a loopback listener makes the ANSWER deterministic
    # and the measured latency is masked. Nothing else here opens a socket: the
    # sources are unconfigured, so the fetch answers the shipped "not
    # configured" sentence without dialling.
    {
        # A run with no destination is refused BEFORE the source is asked, with
        # the canonical `NO_CONNECTED_ACCOUNTS` error and exit 2. This is the
        # guard that stops an empty run looking like a completed one.
        # The live-publish guard: a bare `run` (no `--dry-run`, no
        # `XPST_ALLOW_LIVE_PUBLISH`) publishes to whatever profile it resolves,
        # which is how a reviewer's probe posted to a real channel. It is off by
        # default now, and the refusal names the switch.
        #
        # A recorded DIVERGENCE, and the reason is the point: the shipped engine
        # has no such guard, so on this profile (one connected destination, no
        # source configured) it reports `no_new_videos` and exits 0 while the
        # Rust engine refuses and exits 1. The row pins the Rust exit code; the
        # sentence and the "nothing was written" half are pinned by
        # `crates/xpst-cli/tests/live_guard.rs`, which drives the real binary.
        "name": "run_refused_live_publish_disabled",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "network_probe": True,
        "mask": ["network.detail"],
        "compare": "divergence",
        "rust_exit_code": 1,
        "why": (
            "The Rust batch commands refuse a live publish unless "
            "XPST_ALLOW_LIVE_PUBLISH=1 (or --dry-run); the shipped engine has no "
            "such switch and runs the cycle. The guard exists because a bare "
            "`xpst run` posted to a real channel during this tranche's review. "
            "The Rust refusal's sentence and its 'nothing was written' half are "
            "pinned by `crates/xpst-cli/tests/live_guard.rs`."
        ),
    },
    {
        # …and the same refusal in text mode: the sentence, Rich-wrapped, on
        # stdout, exit 1.
        "name": "run_refused_live_publish_disabled_text",
        "batch_clock": True,
        "tty": True,
        "allow_nonzero": True,
        "argv": ["run"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"NO_COLOR": "1", "TERM": "dumb", "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "network_probe": True,
        "normalize_clock": True,
        "compare": "divergence",
        "rust_exit_code": 1,
        "why": (
            "The same guard in text mode: the Rust CLI prints the refusal sentence "
            "and exits 1 where the shipped engine reports `No new videos to post` "
            "and exits 0."
        ),
    },
    {
        # The destination refusal still wins: a run with nothing connected is a
        # diagnosis, not a publish, so the guard sits after it.
        "name": "run_refused_no_destinations",
        "argv": ["run", "--json"],
        # The live-publish guard sits AFTER the destination refusal, so this row
        # still records the shipped `NO_CONNECTED_ACCOUNTS` document: a run with
        # nothing connected is a diagnosis, not a publish.
        "seed": {"config.yaml": NO_DESTINATIONS_CONFIG},
        "network_probe": True,
        "mask": ["network.detail"],
        "compare": "stdout",
    },
    {
        # The same refusal in text mode: the sentence, the hint and the exit
        # code, with no JSON envelope.
        "name": "run_refused_no_destinations_text",
        "tty": True,
        "env": {"NO_COLOR": "1", "TERM": "dumb"},
        "allow_nonzero": True,
        "argv": ["run"],
        "seed": {"config.yaml": NO_DESTINATIONS_CONFIG},
        "network_probe": True,
        "normalize_clock": True,
        "compare": "text",
    },
    {
        # A run whose only source is unconfigured: the fetch answers the shipped
        # "not configured" sentence, nothing is fetched, and the run reports
        # `no_new_videos` with exit 0 — an honest empty cycle, not a failure.
        "name": "run_no_new_videos",
        "batch_clock": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "compare": "stdout",
    },
    {
        # `--dry-run` reports the same cycle without publishing: the payload is
        # `{dry_run, network, videos}` rather than `{status, network, results}`.
        "name": "run_dry_run_no_new_videos",
        "batch_clock": True,
        "argv": ["run", "--dry-run", "--json"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "network_probe": True,
        "mask": ["network.detail"],
        "compare": "stdout",
    },
    {
        # A run whose source ANSWERS: the scripted yt-dlp lists one entry, the
        # run downloads it and attempts the upload. The destination has no
        # credential, so the row records the uploader's own sentence — and the
        # `files` block proves the download landed in `downloads/` (the defect
        # this row exists for: publishing the item URL left it empty).
        "name": "run_scripted_source_attempted",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_SCRIPTED_SOURCE_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "files": ["downloads/111.mp4"],
        "compare": "stdout",
    },
    {
        # The same run in TEXT mode. The shipped engine's Rich table is a
        # rendering surface the Rust CLI deliberately does not reproduce (the
        # ledger's standing divergence), so this row pins the VERDICT — the exit
        # code and the `nothing was published — …` line — rather than the table.
        # The banner and the per-destination rows are covered by the JSON row
        # above, which is the parity surface.
        "name": "run_scripted_source_attempted_text",
        "batch_clock": True,
        "tty": True,
        "allow_nonzero": True,
        "normalize_clock": True,
        "strip_log_block": True,
        "argv": ["run"],
        "seed": {
            "config.yaml": RUN_SCRIPTED_SOURCE_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "NO_COLOR": "1",
            "TERM": "dumb",
        },
        "network_probe": True,
        # No `mask`: a text row has no JSON payload to mask, and the network
        # detail never reaches the text output.
        "compare": "text",
        # The shipped text mode renders a Rich table (borders, wrapped cells,
        # emoji) that the Rust CLI prints as plain `  - platform: state` lines.
        # The table is the named divergence; the banner and the verdict line are
        # still compared byte for byte.
        "strip_table": True,
    },
    {
        # `filter_new` asks `state.json` under the RAW source id: a record
        # already posted to YouTube under `111` makes the candidate NOT new, so
        # the dry run selects nothing. Asking under `tiktok:111` (the defect)
        # selects it and `run`/`watch` re-publish forever.
        "name": "run_dry_run_already_posted",
        "batch_clock": True,
        "argv": ["run", "--dry-run", "--json"],
        "seed": {
            "config.yaml": RUN_SCRIPTED_SOURCE_CONFIG,
            "state.json": RUN_ALREADY_POSTED_STATE,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "compare": "stdout",
    },
    {
        # A source that cannot be fetched is a per-candidate failure, never a
        # silent `no_new_videos`: the scripted yt-dlp exits non-zero with no
        # stdout, and the run reports the shipped sentence and exits non-zero.
        "name": "run_source_failed",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        # The shipped `fetch_new_videos` swallows the exception and returns
        # `[]`, so Python reports `no_new_videos` with exit 0 for a source that
        # never answered — the false success this card removes. The row records
        # the divergence and the Rust exit code.
        "compare": "divergence",
        "rust_exit_code": 1,
        "why": (
            "the shipped `fetch_new_videos` catches the source exception and returns [], so a "
            "dead source reads as `no_new_videos` with exit 0; the Rust run reports "
            "`source_failed` with the source's own sentence and exits 1 (issue #296)"
        ),
        "seed": {
            "config.yaml": RUN_SCRIPTED_SOURCE_CONFIG,
            "bin/yt-dlp": YTDLP_FAILING,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
    },
    {
        # The pidfile guard: a live holder makes the run refuse with the shipped
        # sentence on STDOUT (not stderr) and exit 1. `pidfile_held` makes the
        # harness take the lock in a child that outlives the command.
        "name": "run_refused_pidfile_held",
        "allow_nonzero": True,
        "mask_stderr": (
            "the shipped `setup_logging` RichHandler block: the Rust CLI has no logging subsystem, so it prints the refusal without the INFO/WARNING preamble"
        ),
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "pidfile_held": True,
        "normalize_clock": True,
        "compare": "text",
    },
    {
        # `watch` refuses at startup for the same reason `run` does — a loop
        # with no destination can never publish — and exits 2.
        "name": "watch_refused_no_destinations",
        "tty": True,
        "env": {"NO_COLOR": "1", "TERM": "dumb"},
        "allow_nonzero": True,
        "argv": ["watch"],
        "seed": {"config.yaml": NO_DESTINATIONS_CONFIG},
        "network_probe": True,
        "normalize_clock": True,
        "compare": "text",
    },
    {
        # `watch` with a live pidfile holder: the loop never starts.
        "name": "watch_refused_pidfile_held",
        "allow_nonzero": True,
        "mask_stderr": (
            "the shipped `setup_logging` RichHandler block: the Rust CLI has no logging subsystem, so it prints the refusal without the INFO/WARNING preamble"
        ),
        "argv": ["watch"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "pidfile_held": True,
        "normalize_clock": True,
        "compare": "text",
    },
    {
        # `schedule run` on a paused queue fires nothing and exits 1. The marker
        # is a sibling file (`schedule.paused.json`), not a field in the store.
        "name": "schedule_run_paused",
        "argv": ["schedule", "run", "--json"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "schedule.json": "[]",
            "schedule.paused.json": json.dumps(
                {"paused": True, "paused_at": "2026-01-01T00:00:00+00:00", "reason": "operator"}
            ),
        },
        "compare": "stdout",
    },
    {
        # Nothing due: `nothing_due` with `processed: 0` and exit 0 — nothing was
        # attempted, so nothing failed.
        "name": "schedule_run_nothing_due",
        "argv": ["schedule", "run", "--json"],
        "seed": {"config.yaml": RUN_ONE_DESTINATION_CONFIG, "schedule.json": "[]"},
        "env": {"XPST_ALLOW_LIVE_PUBLISH": "1"},
        "compare": "stdout",
    },
    {
        # `get_due()`'s selection order: store order, `pending` only, instant
        # comparison. The fixture holds a future entry, a completed one, an
        # unparseable stamp and two due entries in a deliberately non-sorted
        # order — the two due ones must come back in STORE order, not sorted.
        "name": "schedule_run_due_selection_order",
        "argv": ["schedule", "run", "--dry-run", "--json"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "schedule.json": SCHEDULE_DUE_ORDER,
        },
        "compare": "stdout",
    },
    {
        # `backfill --dry-run` selects the destinations each record is missing,
        # in the requested order, over `posted_videos` in store order.
        "name": "backfill_dry_run_candidates",
        "argv": ["backfill", "--dry-run", "--json", "--platforms", "youtube,x"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_CONFIG,
            "state.json": BACKFILL_STATE,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "compare": "stdout",
    },
    {
        # `--limit` truncates the scan before the missing-destination test, so a
        # record past the limit is never a candidate.
        "name": "backfill_dry_run_limit",
        "argv": ["backfill", "--dry-run", "--json", "--platforms", "youtube,x", "--limit", "1"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_CONFIG,
            "state.json": BACKFILL_STATE,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "compare": "stdout",
    },
    {
        # The limit-order row that can SEE the defect: the first record is fully
        # posted, so `--limit 1` selects nothing (the shipped slice happens
        # before the missing test). Applying the limit after the filter would
        # return the second record.
        "name": "backfill_dry_run_limit_skips_complete_first",
        "argv": ["backfill", "--dry-run", "--json", "--platforms", "youtube,x", "--limit", "1"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_CONFIG,
            "state.json": BACKFILL_LIMIT_STATE,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "compare": "stdout",
    },
    {
        # …and `--limit 2` reaches the second record, which is missing X.
        "name": "backfill_dry_run_limit_two",
        "argv": ["backfill", "--dry-run", "--json", "--platforms", "youtube,x", "--limit", "2"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_CONFIG,
            "state.json": BACKFILL_LIMIT_STATE,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "compare": "stdout",
    },
    {
        # An empty state: no candidates, `status: ok`, exit 0.
        "name": "backfill_dry_run_empty",
        "argv": ["backfill", "--dry-run", "--json"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_CONFIG,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "compare": "stdout",
    },
    {
        # The DEFAULT destination set is `list(engine._platforms.keys())` — the
        # engine's own insertion order (youtube, x, instagram, tiktok, threads,
        # bluesky, facebook, rumble), NOT `PUBLISH_DESTINATIONS` (which puts
        # rumble before bluesky). The order is the order `missing_platforms`
        # lists destinations in, so it is byte-compared here.
        #
        # The record is missing every connected destination, so the row's
        # `missing_platforms` IS the destination set.
        "name": "backfill_dry_run_default_destination_order",
        "argv": ["backfill", "--dry-run", "--json"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_CONFIG,
            "state.json": BACKFILL_DEFAULT_ORDER_STATE,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "compare": "stdout",
    },
    {
        # The candidate rule, both halves in one row: a record missing only X is
        # selected with exactly `["x"]`, and a record already posted to every
        # connected destination is NOT selected at all. The empty-object
        # destination is present-but-empty (the shipped engine creates the record
        # for a failed attempt too), so it is not missing either.
        "name": "backfill_dry_run_selects_only_missing_destinations",
        "argv": ["backfill", "--dry-run", "--json"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_CONFIG,
            "state.json": BACKFILL_SELECTION_STATE,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {"XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg"},
        "compare": "stdout",
    },
    {
        # Failure-target resolution, refusal 1: no record with that id.
        "name": "failures_retry_video_not_found",
        "argv": ["failures", "retry", "tiktok:999", "--platform", "youtube", "--json"],
        "seed": {"config.yaml": RUN_ONE_DESTINATION_CONFIG},
        "env": {"XPST_ALLOW_LIVE_PUBLISH": "1"},
        "compare": "stdout",
    },
    {
        # Refusal 2: the record exists but has no failure on that platform.
        "name": "failures_retry_no_recorded_failure",
        "argv": ["failures", "retry", "tiktok:222", "--platform", "youtube", "--json"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "state.json": RETRY_STATE,
        },
        "env": {"XPST_ALLOW_LIVE_PUBLISH": "1"},
        "compare": "stdout",
    },
    {
        # Refusal 3: a recorded failure but no local media file. The search is
        # the shipped glob (`*<id-suffix>*` filtered to the four video suffixes),
        # so a `.txt` beside the id is not a candidate.
        "name": "failures_retry_no_local_file",
        "argv": ["failures", "retry", "tiktok:333", "--platform", "youtube", "--json"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "state.json": RETRY_STATE,
            "downloads/tiktok_333.txt": "not a video",
        },
        "env": {"XPST_ALLOW_LIVE_PUBLISH": "1"},
        "compare": "stdout",
    },
    {
        # Refusal 3, the TYPED half: the same unresolvable target, but the
        # download directory does not exist at all. The shipped `glob` on a
        # missing directory answers an empty list (never an exception), so the
        # verdict is the same `NO_LOCAL_FILE` document — a per-target failure,
        # never a silent skip and never a crash.
        "name": "failures_retry_no_local_file_absent_directory",
        "argv": ["failures", "retry", "tiktok:333", "--platform", "youtube", "--json"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "state.json": RETRY_STATE,
        },
        "env": {"XPST_ALLOW_LIVE_PUBLISH": "1"},
        "compare": "stdout",
    },
    {
        # The target RESOLVES: a composite id (`tiktok:111`) searches on its tail
        # (`111`), the file is found, and the plan carries it. The destination has
        # no credential, so the retry reports the uploader's own sentence with
        # `attempted: true` and `posted: false` — the resolved half of the rule,
        # byte-compared.
        "name": "failures_retry_resolves_a_known_target",
        "batch_clock": True,
        "argv": ["failures", "retry", "tiktok:111", "--platform", "youtube", "--json"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "state.json": RETRY_STATE,
            "downloads/tiktok_111.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "compare": "stdout",
    },
    {
        # The plan resolves and the upload is attempted: the destination has no
        # credential, so the retry reports the uploader's own sentence with
        # `attempted: true` and `posted: false` — never a fabricated success.
        # The media is a real (tiny) mp4 so the probe measures it and the mode
        # question never arises.
        "name": "failures_retry_attempted_no_credential",
        "batch_clock": True,
        "argv": ["failures", "retry", "tiktok:111", "--platform", "youtube", "--json"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "state.json": RETRY_STATE,
            "downloads/tiktok_111.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "compare": "stdout",
    },
    {
        # The cycle stamp, on the branch the shipped `check_and_post` stamps: a
        # source that answers one entry makes the run fetch, download and
        # attempt it, and the run then writes `health.last_check`. The row
        # records `state.json` so the stamp is visible at all — the payload
        # cannot carry it.
        "name": "run_stamps_last_check_after_an_attempt",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_SCRIPTED_SOURCE_CONFIG,
            "state.json": RUN_STAMP_STATE,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "mask_file_keys": ["last_check", "last_attempt", "downloaded_at", "timestamp"],
        "files": ["state.json"],
        "compare": "stdout",
    },
    {
        # …and the branch it does NOT stamp: a source that answers nothing
        # returns early (`engine.py:590`), before `update_last_check_time`, so
        # `last_check` stays null. The round-2 engine stamped it here.
        "name": "run_leaves_last_check_alone_on_an_empty_cycle",
        "batch_clock": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_ONE_DESTINATION_CONFIG,
            "state.json": RUN_STAMP_STATE,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffmpeg"],
        "env": {
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "files": ["state.json"],
        "compare": "stdout",
    },
    {
        # `watch`'s catch-up policy: `Scheduler._needs_catch_up` compares
        # `last_wake_check` with `check_interval * 2` (1800 s), NOT with
        # `schedule.catchup_window` (172800 s). A stamp two hours old is a
        # catch-up under the shipped rule, so the loop prints the shipped line
        # before its first cycle. The loop never exits, so the row is a
        # `timeout` row: the harness kills it and compares what it printed.
        "name": "watch_catch_up_line",
        "batch_clock": True,
        # The catch-up threshold is a property of the pinned instant: two hours
        # is past `check_interval * 2` (1800 s) and nowhere near the old
        # `catchup_window` (172800 s), so the row tells the two rules apart.
        "tty": True,
        "allow_nonzero": True,
        "timeout_s": 3,
        "normalize_clock": True,
        "strip_log_block": True,
        "argv": ["watch"],
        "seed": {
            "config.yaml": RUN_SCRIPTED_SOURCE_CONFIG,
            "state.json": RUN_CATCHUP_STATE,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "NO_COLOR": "1",
            "TERM": "dumb",
        },
        "network_probe": True,
        "compare": "text",
        "strip_table": True,
    },
    {
        # `schedule run`'s LIVE path: the entry is claimed, fired once and
        # marked `failed` with the uploader's own sentence. The round-2 engine
        # claimed it, re-filtered `pending`, reported `nothing_due` and left it
        # in `processing` forever — so the row records `schedule.json` too.
        "name": "schedule_run_live_marks_the_entry_failed",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["schedule", "run", "--json"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "schedule.json": SCHEDULE_DUE_LIVE,
            "downloads/clip1.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "mask_file_keys": ["claimed_at", "completed_at", "failed_at"],
        "files": ["schedule.json"],
        "compare": "stdout",
    },
    {
        # `schedule run`'s TEXT route: a due `content_type: "text"` entry to X
        # with no cookie jar. The shipped engine fires it through
        # `engine.post_text` → `upload_text_to_platform` → `uploader.post_text`,
        # whose failure mapper is `_text_failure` — so the sentence is
        # `X_POST_TEXT_ERROR: …`, not the media path's `X_UPLOAD_ERROR: …`. And
        # `upload_text_to_platform` records NOTHING on failure (no
        # `mark_video_failed`, no `update_platform_health`), while
        # `CrossPostEngine.post_text` still ends with `self.state.save()` — so
        # `state.json` is materialised with the facts it already had and carries
        # no dead-letter record.
        #
        # Both halves were wrong in the Rust engine and no row could see either:
        # the only live `schedule run` row fired a VIDEO entry, and the only
        # `post --text` rows were dry runs.
        "name": "schedule_run_text_entry_reports_the_text_sentence",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["schedule", "run", "--json"],
        "seed": {
            "config.yaml": SCHEDULE_TEXT_CONFIG,
            "schedule.json": SCHEDULE_DUE_TEXT,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "mask_file_keys": ["claimed_at", "completed_at", "failed_at"],
        "files": ["schedule.json", "state.json"],
        "compare": "stdout",
    },
    {
        # A destination `_content_refusal` settles BEFORE `upload_to_platform`
        # (`engine.py:143`) is a real ATTEMPT that failed: the shipped
        # `post_exit_code` counts it (its `attempted()` drops only
        # `already_posted`/`deferred`/`skipped_unconnected`), its
        # `UNSUPPORTED_FORMAT` sentence maps to `EXIT_PLATFORM_UNAVAILABLE`, and
        # `schedule run` therefore marks the entry `failed` and exits 10.
        #
        # The Rust engine read the row as a non-attempt (the pipeline sets
        # `attempted_this_run = false` because no provider was called), so the
        # batch saw no attempt, returned 0 and marked the entry `completed` —
        # a false success on the fire path, inside AND outside the window. No
        # row could see it: every `schedule run` row seeded a video-capable
        # destination.
        "name": "schedule_run_content_refused_destination_fails_the_entry",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["schedule", "run", "--json"],
        "seed": {
            "config.yaml": RUN_BLUESKY_ENABLED_CONFIG,
            "schedule.json": SCHEDULE_DUE_BLUESKY,
            "downloads/clip1.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "mask_file_keys": ["claimed_at", "completed_at", "failed_at"],
        "files": ["schedule.json"],
        "compare": "stdout",
    },
    {
        # The fire path's CONTENT REFUSAL is asked with the ENTRY's own route:
        # a text entry fires through `post_text`, which asks
        # `_content_refusal(platform, "text")`, so a text entry to a video-only
        # destination is a `UNSUPPORTED_FORMAT` row naming the TEXT format and
        # the entry is marked failed with exit 10.
        #
        # The Rust engine asked `_content_refusal(platform, "video")` for every
        # route, found nothing to refuse, and reported NO row at all — the entry
        # was `failed` with an empty `error` and `post_results: {}`, and the
        # batch exited 1 where the shipped engine exits 10. No row could see it:
        # the only live `schedule run` text row targeted X, which implements text.
        "name": "schedule_run_text_entry_to_a_video_only_destination",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["schedule", "run", "--json"],
        "seed": {
            "config.yaml": SCHEDULE_YOUTUBE_ONLY_CONFIG,
            "schedule.json": SCHEDULE_DUE_TEXT_TO_YOUTUBE,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "mask_file_keys": ["claimed_at", "completed_at", "failed_at"],
        "files": ["schedule.json"],
        "compare": "stdout",
    },
    {
        # The same question for the IMAGE route: `post_manual_image` asks
        # `_content_refusal(platform, "image")`, so the sentence names images and
        # the entry fails with exit 10.
        "name": "schedule_run_image_entry_to_a_video_only_destination",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["schedule", "run", "--json"],
        "seed": {
            "config.yaml": SCHEDULE_YOUTUBE_ONLY_CONFIG,
            "schedule.json": SCHEDULE_DUE_IMAGE_TO_YOUTUBE,
            "downloads/pic.png": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "mask_file_keys": ["claimed_at", "completed_at", "failed_at"],
        "files": ["schedule.json"],
        "compare": "stdout",
    },
    {
        # A requested-but-UNCONNECTED destination is `skipped_unconnected_result`
        # in the shipped `post_manual`, so the anti-bot gate is never asked about
        # it. The Rust engine passed the REQUESTED set as the connected set, so
        # outside the window the entry was stamped with the gate's deferral and
        # REQUEUED (`pending`, `scheduled_time` moved to the window opening)
        # where the shipped engine marks it FAILED with the skip's own sentence
        # and leaves the entry alone. The batch still exits 0 on both sides:
        # nothing was attempted and nothing failed.
        "name": "schedule_run_unconnected_destination_is_a_failed_fire",
        "window_clock": True,
        "allow_nonzero": True,
        "argv": ["schedule", "run", "--json"],
        "seed": {
            "config.yaml": SCHEDULE_YOUTUBE_ONLY_CONFIG,
            "schedule.json": SCHEDULE_DUE_UNCONNECTED,
            "downloads/clip1.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "mask_file_keys": ["claimed_at", "completed_at", "failed_at"],
        "files": ["schedule.json"],
        "compare": "stdout",
    },
    {
        # `backfill`'s LIVE path: the shipped engine re-posts through
        # `post_manual`, which keys on the FILE (`<stem>-<content_hash[:8]>`) and
        # writes a NEW record; the original record's `posted_to` is untouched.
        # Keying on the record id instead left the two engines with different
        # `state.json` documents for the same act.
        "name": "backfill_live_keys_the_record_on_the_file",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["backfill", "--json", "--platforms", "youtube"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "state.json": BACKFILL_LIVE_STATE,
            "downloads/clip1.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "mask_file_keys": [
            "last_check",
            "last_attempt",
            "downloaded_at",
            "timestamp",
            "last_wake_check",
            "source_url",
            "source_platform",
            "caption",
            "content_hash",
            "last_success",
            "last_check",
            "last_wake_check",
            "downloaded_at",
            "last_attempt",
            "source_url",
            "content_hash",
            "caption",
            "source_platform",
            "last_check",
            "last_wake_check",
            "downloaded_at",
            "last_attempt",
            "content_hash",
            "last_check",
            "last_wake_check",
            "source_url",
            "downloaded_at",
            "last_attempt",
            "content_hash",
            "caption",
            "source_platform",
            "downloaded_at",
            "last_attempt",
            "content_hash",
            "last_check",
            "last_wake_check",
            "source_url",
            "downloaded_at",
            "last_attempt",
            "content_hash",
            "caption",
        ],
        "files": ["state.json"],
        "compare": "stdout",
    },
    {
        # The anti-bot gate on the BATCH path. The shipped `check_and_post` →
        # `_process_video` reaches `upload_to_platform` with
        # `ignore_window=False`, so outside 08:00–23:00 local the gate answers
        # `Outside posting hours (8am-11pm), deferred` as a FAILED row and
        # NOTHING is queued. The Rust engine used to DEFER (queue a
        # `schedule.json` entry, the manual surfaces' behaviour), report
        # `video_id: null` with no destination rows, and exit 10.
        #
        # `window_clock` pins 03:00 UTC (outside the window under the pinned
        # `TZ=UTC`), and the row records `schedule.json` so "nothing was queued"
        # is an assertion rather than a claim.
        "name": "run_outside_the_window_fails_the_gate",
        "window_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_SCRIPTED_SOURCE_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "files_absent": ["schedule.json"],
        # The shipped `check_and_post` → `_process_video` ends with
        # `self.state.save()` after each video, so a candidate the gate refused
        # still materialises `state.json` — with the facts it already had, and a
        # legacy `health` section gaining `sources` at the END. The Rust engine
        # wrote nothing here, which no row could see because no batch row
        # recorded `state.json`.
        "files_absent_after": ["state.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # The same gate on `backfill`: the shipped `engine.backfill` →
        # `post_manual` also reaches `upload_to_platform` with
        # `ignore_window=False`, so the candidate FAILS with the gate's sentence
        # (the file-derived id and the record's caption still name it) and
        # nothing is queued.
        "name": "backfill_outside_the_window_fails_the_gate",
        "window_clock": True,
        "allow_nonzero": True,
        "argv": ["backfill", "--json", "--platforms", "youtube"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "state.json": BACKFILL_LIVE_STATE,
            "downloads/clip1.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "files_absent": ["schedule.json"],
        # `post_manual` ends with `self.state.save()`, so a candidate the gate
        # refused still materialises `state.json` (a legacy `health` section
        # gaining `sources` at the END). The Rust engine left the seed untouched.
        "files_absent_after": ["state.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # The same gate on `backfill`, with a PARTIALLY posted record: `111` is
        # already live on YouTube and still missing X. The shipped
        # `engine.backfill` → `post_manual(missing_platforms)` asks the gate per
        # candidate with the record's OWN missing set (`engine.py:1370-1371`), so
        # YouTube is an `already_posted` no-op (`published`) and only X carries
        # the gate's sentence. The Rust engine asked the gate ONCE with the
        # REQUESTED set, which reported YouTube FAILED for a post that was
        # already live — a whole-document divergence no row could see, because
        # every batch row seeded an EMPTY `posted_videos`.
        "name": "backfill_outside_the_window_asks_each_candidates_own_missing_set",
        "window_clock": True,
        "allow_nonzero": True,
        "argv": ["backfill", "--json", "--platforms", "youtube,x"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_SOURCE_CONFIG,
            "downloads/111.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "seed_json": {"state.json": RUN_PARTIAL_STATE},
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "files_absent": ["schedule.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # A requested-but-unconnected destination is a ROW, not a silent drop
        # (R3). The shipped `post_manual` records a row per requested platform
        # and asks whether an uploader exists (`engine.py:832-836`), so threads
        # is `skipped_unconnected_result` and the batch exits 0. The Rust engine
        # built rows only for the destinations the plan produced, so threads
        # vanished from the document and the batch exited 1.
        "name": "backfill_reports_a_requested_but_unconnected_destination",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["backfill", "--json", "--platforms", "youtube,threads"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_SOURCE_CONFIG,
            "downloads/111.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "seed_json": {"state.json": BACKFILL_UNCONNECTED_STATE},
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "files_absent": ["schedule.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # `_content_refusal` settles a destination whose content profile cannot
        # publish the format BEFORE `upload_to_platform` (`engine.py:143`), so
        # the anti-bot gate is never asked about it. The Rust engine asked the
        # gate with the whole requested set, stamped `Outside posting hours
        # (8am-11pm), deferred` onto bluesky, and — because the gate's row
        # carries `metadata.deferred` — the batch verdict read it as a
        # non-attempt and exited 0 where the shipped engine exits 10.
        "name": "backfill_outside_the_window_refuses_an_unsupported_destination",
        "window_clock": True,
        "allow_nonzero": True,
        "argv": ["backfill", "--json", "--platforms", "bluesky"],
        "seed": {
            "config.yaml": RUN_BLUESKY_ENABLED_CONFIG,
            "downloads/111.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "seed_json": {"state.json": BACKFILL_UNCONNECTED_STATE},
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "files_absent": ["schedule.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # A Bluesky-ONLY profile is refused before the source is asked: the
        # shipped `_refuse_unless_routed` resolves the VIDEO route, nothing
        # connected accepts video, and the refusal is the resolver's own
        # `NO_ROUTE_FOR_FORMAT` with exit 2. That refusal is what survives the
        # connected-set change — the destination SET is the connected set, but
        # the zero-destination refusal is still the route's.
        #
        # (`run` has no content refusal: `check_and_post` → `_process_video` goes
        # straight to `upload_to_platform`, which asks the anti-bot gate FIRST
        # and only then encodes. The `backfill` row above is the surface that
        # DOES refuse on content, because `post_manual` calls `_content_refusal`.)
        "name": "run_outside_the_window_refuses_a_bluesky_only_profile",
        "window_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_BLUESKY_ENABLED_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "files_absent": ["schedule.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # The same gate on `failures retry`: the shipped
        # `execute_failure_retry` → `post_manual` reaches `upload_to_platform`
        # with `ignore_window=False`, so the retry reports `attempted: true`,
        # `posted: false`, `RETRY_FAILED` and the gate's own sentence — and
        # nothing is queued. The Rust engine used to defer and then report
        # `retry failed` with no sentence at all.
        "name": "failures_retry_outside_the_window_fails_the_gate",
        "window_clock": True,
        "allow_nonzero": True,
        "argv": ["failures", "retry", "tiktok:111", "--platform", "youtube", "--json"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "state.json": RETRY_STATE,
            "downloads/tiktok_111.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "files_absent": ["schedule.json"],
        # `execute_failure_retry` → `post_manual` ends with `self.state.save()`,
        # so a refused retry still materialises `state.json` (a legacy `health`
        # section gaining `sources` at the END). The Rust engine left the seed
        # untouched.
        "files_absent_after": ["state.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # `schedule run` is the ONE batch surface that requeues on the gate: the
        # shipped `cli.py:6839` G11 branch asks `metadata.deferred` on every row
        # and puts the entry back to `pending` with the window's own resume
        # instant — never `failed`. The Rust engine asked the outcome WORD, so
        # the gate's row was marked `failed` and the entry was lost.
        "name": "schedule_run_outside_the_window_requeues",
        "window_clock": True,
        "allow_nonzero": True,
        "argv": ["schedule", "run", "--json"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "schedule.json": SCHEDULE_DUE_LIVE,
            "downloads/clip1.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "mask_file_keys": ["claimed_at", "completed_at", "failed_at"],
        "files": ["schedule.json"],
        # The shipped fire path calls `engine.post_manual` / `engine.post_text`,
        # both of which end with `self.state.save()` — so an entry the gate
        # refused still materialises `state.json` (491 B in the shipped engine,
        # ABSENT in the Rust one, which no row could see because no batch row
        # recorded `state.json`).
        "files_absent_after": ["state.json"],
        "compare": "stdout",
    },
    {
        # The gate's `metadata.resume_after` is the shipped
        # `AntiBotProtection.next_posting_time().isoformat()` — a LOCAL datetime,
        # so the sentence carries the machine's own offset. The Rust engine
        # rendered it in UTC (`2026-12-09T15:00:00+00:00` where the shipped
        # engine says `2026-12-09T08:00:00-07:00`), which no row could see
        # because every batch row ran under the pinned `TZ=UTC`, where the two
        # renderings are the same string. This row pins a real zone.
        "name": "run_outside_the_window_names_the_local_resume",
        # 2026-12-09T09:00Z = 02:00 America/Denver, OUTSIDE the window. The
        # shared `WINDOW_CLOCK` is 03:00Z, which is 20:00 the previous evening in
        # Denver — inside the window, so a row pinned to it never reaches the gate.
        "window_clock": "1796806800000",
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_SCRIPTED_SOURCE_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "TZ": "America/Denver",
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "files_absent": ["schedule.json"],
        "compare": "stdout",
    },
    {
        # `run` OUTSIDE the window with a PARTIALLY posted record: `111` is
        # already live on YouTube and still missing X. The shipped
        # `_process_video` asks `state.is_video_posted` per destination BEFORE it
        # builds an uploader (`engine.py:726`), so YouTube is an `already_posted`
        # no-op (`published`) and only X reaches the anti-bot gate. The Rust
        # engine asked the gate once with the whole requested set, which reported
        # YouTube FAILED for a post that was already live — invisible to
        # `run_already_posted_destination_is_a_noop`, which pins the clock INSIDE
        # the window (where both engines agree).
        "name": "run_outside_the_window_settles_an_already_posted_destination",
        "window_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_SOURCE_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "seed_json": {"state.json": RUN_PARTIAL_STATE},
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "files_absent": ["schedule.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # The bidirectional cycle INSIDE the posting window: the record key is
        # the composite `tiktok:111`, and the post goes to the OTHER platform
        # (youtube) only. The round-2 engine keyed on the raw id and published
        # to the run's resolved targets.
        "name": "run_bidirectional_inside_the_window",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--bidirectional", "--json"],
        "seed": {
            "config.yaml": BIDIRECTIONAL_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "compare": "stdout",
    },
    {
        # …and OUTSIDE it: `check_and_post_bidirectional` returns before it
        # fetches, so nothing is downloaded and the run reports
        # `no_new_videos` with exit 0. The round-2 engine downloaded the file
        # and attempted a publish at 03:00 local.
        "name": "run_bidirectional_outside_the_window",
        "window_clock": True,
        "argv": ["run", "--bidirectional", "--json"],
        "seed": {
            "config.yaml": BIDIRECTIONAL_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "compare": "stdout",
    },
    {
        # A destination the shipped engine already recorded as posted is an
        # `already_posted` no-op: success, no provider call, and the batch verdict
        # reads it as a non-attempt. The Rust engine re-attempted it and reported
        # a failed row for a post that is already live.
        "name": "run_already_posted_destination_is_a_noop",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_SOURCE_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "seed_json": {"state.json": RUN_ALREADY_POSTED_PARTIAL_STATE},
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "mask_file_keys": ["last_check", "last_attempt", "downloaded_at", "timestamp"],
        "files": ["state.json"],
        "compare": "stdout",
    },
    {
        # A record an older engine wrote keeps its own keys: the id under the
        # legacy `post_id` spelling and no `timestamp`. The shipped engine mutates
        # the raw dict, so the record survives the run byte for byte.
        "name": "run_keeps_a_legacy_record_shape",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_SCRIPTED_SOURCE_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "seed_json": {"state.json": RUN_LEGACY_RECORD_STATE},
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "mask_file_keys": ["last_check", "last_attempt", "downloaded_at", "timestamp"],
        "files": ["state.json"],
        "compare": "stdout",
    },
    {
        # A run whose destination set is the CONNECTED set, not the video route:
        # YouTube (video) beside Bluesky (text-only). The shipped
        # `check_and_post` iterates `engine._platforms` and `_process_video` has
        # no `_content_refusal`, so Bluesky is an ATTEMPT that fails in the
        # encoder (`Encoding failed: Unknown platform: bluesky`) and the batch
        # exits 1. The Rust `run` served the video route, so Bluesky was missing
        # from the document and the run reported only YouTube.
        "name": "run_attempts_a_text_only_destination_beside_a_video_one",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_VIDEO_AND_TEXT_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "files_absent": ["schedule.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # The severity case: `111` is already live on YouTube and still missing
        # on Bluesky. The shipped `filter_new` asks EVERY initialised uploader,
        # so the candidate is new and the run reports `partial_success: true`
        # with exit 1. The Rust `filter_new` asked only the video route, called
        # the video "fully posted" and reported `no_new_videos` with exit 0 — a
        # false success for a destination that never got the post.
        "name": "run_partial_success_when_a_text_only_destination_is_missing",
        "batch_clock": True,
        "allow_nonzero": True,
        "argv": ["run", "--json"],
        "seed": {
            "config.yaml": RUN_VIDEO_AND_TEXT_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "seed_json": {"state.json": RUN_ALREADY_POSTED_PARTIAL_STATE},
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "files_absent": ["schedule.json"],
        "mask_file_keys": ["last_check", "last_wake_check", "last_error_at"],
        "compare": "stdout",
    },
    {
        # `run --dry-run` serves `list(engine._platforms.keys())` — the CONNECTED
        # set (`cli.py:744`), not the video route. The Rust dry run served the
        # route, so the same profile reported `["youtube"]` where the shipped
        # engine reports `["youtube", "bluesky"]`.
        "name": "run_dry_run_serves_the_connected_set",
        "batch_clock": True,
        "argv": ["run", "--dry-run", "--json"],
        "seed": {
            "config.yaml": RUN_VIDEO_AND_TEXT_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
        },
        "network_probe": True,
        "mask": ["network.detail"],
        "compare": "stdout",
    },
    {
        # `watch` OUTSIDE the window with a destination already live: the shipped
        # `_process_video` settles `state.is_video_posted` BEFORE the gate
        # (`engine.py:726`), so YouTube is `OK` and only X is deferred. The Rust
        # watch passed an EMPTY already-posted set, so YouTube was stamped with
        # the gate's deferral — B44's defect, fixed for `run`/`xpst_run` and left
        # in `watch`. The loop never exits, so the row is a `timeout` row.
        "name": "watch_outside_the_window_settles_an_already_posted_destination",
        "window_clock": True,
        "tty": True,
        "allow_nonzero": True,
        "timeout_s": 3,
        "normalize_clock": True,
        "strip_log_block": True,
        "argv": ["watch"],
        "seed": {
            "config.yaml": RUN_TWO_DESTINATIONS_SOURCE_CONFIG,
            "bin/yt-dlp": YTDLP_ONE_ENTRY,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "seed_json": {"state.json": RUN_ALREADY_POSTED_PARTIAL_STATE},
        "executable": ["bin/yt-dlp", "bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_YTDLP_PATH": "PROFILE/bin/yt-dlp",
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "NO_COLOR": "1",
            "TERM": "dumb",
        },
        "network_probe": True,
        "compare": "text",
        "strip_table": True,
    },
    {
        # The same retry in text mode: the "Retrying …" line, then the failure.
        "name": "failures_retry_attempted_no_credential_text",
        "batch_clock": True,
        "tty": True,
        "allow_nonzero": True,
        "normalize_clock": True,
        "strip_log_block": True,
        "argv": ["failures", "retry", "tiktok:111", "--platform", "youtube"],
        "seed": {
            "config.yaml": RETRY_CONFIG,
            "state.json": RETRY_STATE,
            "downloads/tiktok_111.mp4": "x" * 64,
            "bin/ffprobe": FFPROBE_STUB,
            "bin/ffmpeg": FFMPEG_STUB,
        },
        "executable": ["bin/ffprobe", "bin/ffmpeg"],
        "env": {
            "XPST_FFPROBE_PATH": "PROFILE/bin/ffprobe",
            "XPST_FFMPEG_PATH": "PROFILE/bin/ffmpeg",
            "XPST_ALLOW_LIVE_PUBLISH": "1",
            "NO_COLOR": "1",
            "TERM": "dumb",
        },
        "compare": "text",
    },
]


def seed_profile(scenario: dict, profile: Path) -> None:
    # A `seed_json` block is written the way the shipped `StateStore` writes it
    # (`json.dump` defaults: `, ` / `: ` separators, no indent), so a row that
    # records the file after the run compares the ENGINE's own bytes rather than
    # a pretty-printed seed the engine would never produce.
    for relative, document in (scenario.get("seed_json") or {}).items():
        target = profile / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(
            json.dumps(document).replace("PROFILE", str(profile)), encoding="utf-8"
        )
    for relative, text in scenario["seed"].items():
        target = profile / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        # `PROFILE` is the scratch profile itself, so a seeded config can name a
        # path inside it (a local source folder, a download directory).
        # `DEAD_ENDPOINT` is the dead loopback base a `dead_endpoints` row pins
        # every provider host to (see `dead_endpoint_env`), so a seeded token
        # document can name it as its `token_uri` and the refresh never leaves
        # the machine.
        target.write_text(
            text.replace("PROFILE", str(profile)).replace(
                "DEAD_ENDPOINT", dead_endpoint()
            ),
            encoding="utf-8",
        )
    # A file whose bytes are not text (a still image's header) is recorded as
    # base64 and written verbatim, so an image row is a real header read rather
    # than a text file wearing a `.png` name.
    for relative, encoded in (scenario.get("binary") or {}).items():
        target = profile / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(base64.b64decode(encoded))
    # A seeded stand-in binary has to be executable: `readiness` runs
    # `ffmpeg -version` and `yt-dlp --version`, and a non-executable file is
    # skipped by the resolver, which would make the row machine-dependent.
    for relative in scenario.get("executable") or []:
        (profile / relative).chmod(0o755)
    # A SQLite ledger (`analytics.db`) cannot be seeded as text. The statements
    # are recorded in the fixture and replayed by the Rust test, so both engines
    # read a database built from the same DDL and rows.
    for relative, statements in (scenario.get("sqlite") or {}).items():
        import sqlite3

        target = profile / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        connection = sqlite3.connect(target)
        for statement in statements:
            connection.execute(statement)
        connection.commit()
        connection.close()
    # A credential the command reads from the encrypted store (the dashboard API
    # token `bio` masks) is written with the REAL Python store, so both engines
    # read the same value instead of each generating its own.
    for key, value in (scenario.get("credential") or {}).items():
        from xpst.utils.credentials import CredentialStore

        CredentialStore(str(profile)).store(key, value)
    # JSON credentials the command under test reads from the encrypted store (a
    # stored stream key, an app credential), written with the REAL Python store
    # so both engines start from identical material.
    for key, value in (scenario.get("credential_json") or {}).items():
        from xpst.utils.credentials import CredentialStore

        CredentialStore(str(profile)).store_json(key, value)
    if "snapshot_epoch" in scenario:
        for path in profile.glob("schedule.json.paused-*"):
            os.utime(path, (scenario["snapshot_epoch"], scenario["snapshot_epoch"]))


def plugin_probe_rows(plugin_dir: Path) -> str:
    """The rows the shipped `PluginManager` reports for `plugin_dir`.

    This is the contract between the two halves of `plugins list`: the Rust
    engine asks an interpreter for exactly this document and renders it. The
    capture records it as `bin/plugins.json`, so the checked-in fixture does not
    depend on the test machine having an importable engine — and the stand-in
    interpreter only answers when it was asked about the profile's own plugin
    directory, so a wrong resolution shows up as an empty list.
    """
    from xpst.plugins import PluginManager

    manager = PluginManager(plugin_dir)
    manager.discover()
    rows = []
    for summary in manager.list_plugins():
        detail = manager.get(summary["name"]) or {}
        row = dict(summary)
        row["config_options"] = detail.get("config_options", [])
        rows.append(row)
    return json.dumps(rows, default=str)


def materialize_plugin_probes() -> None:
    """Seed `bin/plugins.json` for every scenario that declares `plugin_probe`."""
    for scenario in SCENARIOS:
        if not scenario.get("plugin_probe"):
            continue
        scratch = Path(tempfile.mkdtemp(prefix="xpst-plugin-probe-"))
        try:
            seed_profile(scenario, scratch)
            rows = plugin_probe_rows(scratch / ".xpst" / "plugins")
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
        scenario["seed"]["bin/plugins.json"] = rows


def argv_for(scenario: dict, profile: Path) -> list[str]:
    argv = [
        argument.replace("MISSING", str(profile / "does-not-exist.yaml"))
        for argument in scenario["argv"]
    ]
    for token, relative in scenario.get("substitutions", {}).items():
        argv = [argument.replace(token, str(profile / relative)) for argument in argv]
    # `PROFILE` is the scratch profile itself: a scenario that writes a file
    # names it inside the profile so the run stays hermetic.
    return [argument.replace("PROFILE", str(profile)) for argument in argv]


def config_dir_for(scenario: dict, profile: Path) -> Path:
    """The profile directory both engines are pointed at.

    `config_dir` pins it to a subdirectory of the scratch profile. The config
    write commands need that: Python resolves `~/.xpst/config.yaml` from HOME
    (and `config import` hardcodes it), while the Rust engine resolves
    `XPST_CONFIG_DIR`. Pointing HOME at the profile and XPST_CONFIG_DIR at
    `<profile>/.xpst` makes both engines touch the same file, which is what
    makes a byte comparison meaningful.
    """
    suffix = scenario.get("config_dir", "")
    return profile / suffix if suffix else profile


def env_for(scenario: dict, profile: Path) -> dict[str, str]:
    env = dict(os.environ)
    # Inherited `XPST_*` overrides would make the fixture machine-dependent:
    # `XPSTConfig.load` applies them above the file, so a developer with
    # `XPST_X_AUTH_MODE` exported would capture a different payload than CI.
    # `XPST_CONFIG_DIR` is set below, and a scenario's own `env` block is
    # applied after this, so both still win.
    for name in [name for name in env if name.startswith("XPST_")]:
        del env[name]
    # Pin the rendering variables after the purge; a scenario's own `env` is
    # applied last so a row can deliberately vary one of them.
    env.update(PINNED_ENV)
    env["XPST_CONFIG_DIR"] = str(config_dir_for(scenario, profile))
    env["PYTHONPATH"] = str(REPO / "src")
    # Rich wraps at the terminal width when one is attached (`Console.size`
    # asks fds 0/1/2), so an interactive capture would record a different
    # fixture than CI. Pinning COLUMNS makes both engines agree everywhere.
    env["COLUMNS"] = "80"
    # A scenario's HOME is a *config* sandbox, not a Python environment. A
    # `pip install --user` puts the distribution metadata under
    # `~/.local/lib/...`, so re-pointing HOME hides it and the engine dies with
    # `PackageNotFoundError` before it parses an argument — which is how the
    # config scenarios went red on a runner whose pip installs to the user site
    # while passing on a developer machine with a system-wide install. Pin the
    # user base to the one this process actually has.
    user_base = env.get("PYTHONUSERBASE") or str(Path.home() / ".local")
    # The pinned block (see `PINNED_ENVIRONMENT`); a scenario's own `env` is
    # applied below and wins.
    env.update(PINNED_ENVIRONMENT)
    # A scenario that re-points HOME (directly or through `config_dir`) must keep
    # the interpreter's user base visible, or a `pip install --user` distribution
    # disappears and the engine dies before it parses an argument.
    if scenario.get("config_dir") or "HOME" in (scenario.get("env") or {}):
        env["HOME"] = str(profile)
        env["PYTHONUSERBASE"] = user_base
    for name, value in scenario.get("env", {}).items():
        env[name] = value.replace("PROFILE", str(profile))
    # A `window_clock` row pins both engines' clocks to the instant it records.
    # Applied after the scenario's own `env` so a row cannot accidentally
    # override the pin it is compared under.
    if scenario.get("window_clock"):
        # A row may pin its own instant (a real zone needs one that is outside
        # the window in THAT zone, not just under the harness's `TZ=UTC`).
        pinned = scenario["window_clock"]
        env["XPST_NOW_MS"] = pinned if isinstance(pinned, str) else window_clock()
    if scenario.get("batch_clock"):
        env["XPST_NOW_MS"] = batch_clock()
    return env


def strip_log_block(text: str) -> str:
    """Remove a `RichHandler` log block from merged pty output.

    A `tty` row has one stream, so the shipped engine's `setup_logging` block
    arrives interleaved with the command's own lines. The Rust CLI has no
    logging subsystem, so the block is a named divergence — but the command's
    own output is still compared exactly, which means the block has to be
    removed rather than the whole row masked.

    A block line is either the `[MM/DD/YY HH:MM:SS] LEVEL    message` head or a
    continuation under the 20-cell gutter (`LogRender`'s blank time column plus
    the level column). Both are recognised after `normalize_clock` has replaced
    the stamp, so the shape is `[<TIME>]` or 20 spaces.
    """
    kept = []
    for line in text.split("\n"):
        if line.startswith("[<TIME>]"):
            continue
        if line.startswith(" " * 20) and line.strip():
            continue
        kept.append(line)
    return "\n".join(kept)


def strip_table(text: str) -> str:
    """Remove a Rich table from merged pty output.

    The shipped `run`/`backfill` text mode renders `_display_result`'s Rich
    table (box borders, wrapped cells, an emoji status). The Rust CLI prints the
    same facts as plain `  - platform: state` lines, which is the ledger's
    standing text-mode divergence. The table is removed so the banner, the
    `Caption:` line and the verdict line are still compared byte for byte.
    """
    kept = []
    for line in text.split("\n"):
        stripped = line.strip()
        if stripped[:1] in ("┏", "┡", "└", "┃", "│", "┌", "├", "└"):
            continue
        # The table's own header rows (`111 - ❌ Failed`, `Caption: …`) are part
        # of the rendering the Rust CLI replaces with plain lines.
        if stripped.endswith(" - ❌ Failed") or stripped.startswith("Caption: "):
            continue
        # …and the Rust CLI's plain replacement for the table: `  - platform:
        # state` plus its indented error continuation. The blank line the
        # shipped `_display_result` prints before its table goes with them.
        if stripped.startswith("- ") or line.startswith("    "):
            continue
        # The crash-recovery prompt `watch` prints before its first cycle
        # (`_check_crash_recovery` → `CrashRecoveryManager.check_and_recover`):
        # the warning line, the table (removed above), the blank line after it
        # and the `Retry incomplete uploads? …` question. The Rust CLI has no
        # crash-recovery subsystem, which is a named divergence.
        if stripped.startswith("⚠️  Found ") and "incomplete upload(s)" in stripped:
            continue
        if stripped.startswith("Retry incomplete uploads?"):
            continue
        if stripped == "Aborted!":
            continue
        if not stripped and kept and kept[-1].startswith("xPST - Checking"):
            continue
        if (
            not stripped
            and kept
            and kept[-1].startswith("xPST - ")
            and "watching every" in kept[-1]
        ):
            continue
        # The shipped `watch` prints `Next check in …` after its cycle; the Rust
        # loop prints the same line, but the shipped engine's crash-recovery
        # prompt (removed above) consumed the cycle, so the row compares the
        # banner and the per-destination rows only.
        if stripped.startswith("Next check in "):
            continue
        # The Rust CLI's plain per-result header (`<video_id>: <caption>`), which
        # stands where the shipped `_display_result` prints its table title.
        if kept and kept[-1].startswith("xPST - Checking") and ": " in stripped:
            continue
        kept.append(line)
    return "\n".join(kept)


def mask_line_prefixes(text: str, prefixes: list[str] | None) -> str:
    """Replace the tail of any line that starts with a named prefix.

    `plugins docs` stamps `Auto-generated on <wall clock>` and `analytics
    export` writes `"exported_at": "<wall clock>"`; two runs never agree on
    either. The prefix is kept, so the key is still compared and only the value
    after it is blanked.
    """
    if not prefixes:
        return text
    lines = []
    for line in text.split("\n"):
        for prefix in prefixes:
            if line.startswith(prefix):
                line = prefix + "<MASK>"
                break
        lines.append(line)
    return "\n".join(lines)


def normalize(payload, profile: Path, mask: list[str] | None = None,
              mask_findings: list[str] | None = None,
              mask_checks: list[str] | None = None,
              mask_lines: list[str] | None = None):
    """Strip the values that cannot be compared across machines.

    * the scratch profile's absolute path becomes `<PROFILE>` (a payload that
      reports where it wrote a file must not pin this run's temp dir);
    * a snapshot's `modified_at` is machine-local, so it is dropped and the file
      name is compared instead;
    * `mask` names payload paths that carry the wall clock (`paused_at`,
      `checked_at`), which two runs never agree on;
    * `mask_lines` names line prefixes whose value is the wall clock
      (`Auto-generated on `, `  "exported_at": `); the prefix survives so the
      key is still compared;
    * `mask_findings` names `kb doctor` findings whose answer depends on the
      interpreter's installed packages (`dependencies`). The finding is blanked
      and the severity count it contributed is decremented, so every other
      finding and the remaining counts are still compared exactly.
    """
    if isinstance(payload, str):
        return mask_line_prefixes(payload.replace(str(profile), "<PROFILE>"), mask_lines)
    if isinstance(payload, list):
        return [
            normalize(item, profile, mask, mask_findings, mask_checks, mask_lines)
            for item in payload
        ]
    if isinstance(payload, dict):
        result = {
            key: normalize(value, profile, mask, mask_findings, mask_checks, mask_lines)
            for key, value in payload.items()
        }
        if "paused_snapshots" in result:
            for snapshot in result["paused_snapshots"]:
                snapshot.pop("modified_at", None)
                if isinstance(snapshot.get("file"), str):
                    snapshot["file"] = Path(snapshot["file"]).name
        for path in mask or []:
            if path in result:
                result[path] = "<TS>"
        # `mask_checks` names readiness checks whose answer is a property of the
        # machine rather than of the engine (the `python` row: a Rust binary has
        # no Python runtime to version). The row keeps its id, label, ok,
        # severity and action; only the message and details are blanked, so a
        # dropped or reordered row still fails.
        for key in ("checks", "blocking", "warnings"):
            for check in result.get(key) or []:
                if not isinstance(check, dict) or check.get("id") not in (mask_checks or []):
                    continue
                check["message"] = "<ENV>"
                check["details"] = "<ENV>"
        for check in mask_findings or []:
            for finding in result.get("findings") or []:
                if not isinstance(finding, dict) or finding.get("check") != check:
                    continue
                if finding.get("severity") == "warning":
                    result["warning_count"] = max(0, result.get("warning_count", 0) - 1)
                elif finding.get("severity") == "error":
                    result["error_count"] = max(0, result.get("error_count", 0) - 1)
                finding["severity"] = "<ENV>"
                finding["message"] = "<ENV>"
        return result
    return payload


CLOCK_PATTERNS = (
    # `_backup_corrupt_config_file` names the copy with `int(time.time())`.
    (re.compile(r"corrupt_\d+"), "corrupt_<EPOCH>"),
    # `RichHandler`'s default `log_time_format` is `[%x %X]`.
    (re.compile(r"\[\d{2}/\d{2}/\d{2} \d{2}:\d{2}:\d{2}\]"), "[<TIME>]"),
)


def normalize_clock(text: str) -> str:
    """Replace the two wall-clock values a config-error row carries.

    The backup name embeds the epoch and the log block embeds the local time;
    two runs never agree on either, so a `normalize_clock` scenario records the
    text with both replaced.
    """
    for pattern, replacement in CLOCK_PATTERNS:
        text = pattern.sub(replacement, text)
    return text


def mask_file_keys(text: str, keys: list[str] | None) -> str:
    """Replace the *values* of named keys inside a written JSON file.

    `schedule add` writes a `uuid4` id, an operation id and a wall-clock
    `created_at` into `schedule.json`; two runs never agree on them. Only those
    values are substituted — every other byte, including the key order and the
    `json.dump(indent=2)` separators, is still compared, which is the contract
    the fire path reads back.

    A `state.json` is an OBJECT whose `posted_videos` is a map of records, so
    the walk descends into every nested object as well as into a top-level
    array: a `last_check`/`last_wake_check` stamp lives under `health`, and a
    `claimed_at` under a schedule entry. The substitution is textual, so a value
    that also appears elsewhere in the file is replaced there too — which is why
    a row masks only wall-clock stamps, never a value the engine chose.
    """
    if not keys:
        return text
    try:
        document = json.loads(text)
    except ValueError:
        return text

    def walk(node):
        if isinstance(node, dict):
            for key, value in node.items():
                # A `null` is NOT a wall clock: masking it would turn "the
                # engine never stamped this" into "it stamped something", which
                # is exactly the distinction a `last_check` row exists to pin.
                if key in keys and value is not None:
                    text_holder.append(json.dumps(value))
                walk(value)
        elif isinstance(node, list):
            for item in node:
                walk(item)

    text_holder: list[str] = []
    walk(document)
    for serialized in text_holder:
        text = text.replace(serialized, '"<TS>"')
    return text
def mask_payload(payload, mask: list[str] | None):
    """Replace the values `mask` names, wherever they appear.

    A bare name (`checked_at`) is replaced at ANY depth — the doctor payload
    carries it once per provider. A dotted name (`environment.network.detail`)
    is a path, and a segment that is not a key selects the list element whose
    `name` field matches it. Masked values become `"<TS>"`, so the rest of the
    document is still compared byte for byte.
    """
    if not mask:
        return payload

    def walk(value, keys):
        if not keys:
            return "<TS>"
        head, rest = keys[0], keys[1:]
        if isinstance(value, dict):
            if head in value:
                value[head] = walk(value[head], rest)
            return value
        if isinstance(value, list):
            for item in value:
                if isinstance(item, dict) and item.get("name") == head:
                    walk(item, rest)
            return value
        return value

    for entry in mask:
        if "." in entry:
            walk(payload, entry.split("."))
        else:
            def replace(value):
                if isinstance(value, dict):
                    for key in list(value):
                        if key == entry:
                            value[key] = "<TS>"
                        else:
                            replace(value[key])
                elif isinstance(value, list):
                    for item in value:
                        replace(item)

            replace(payload)
    return payload


def masked_stdout(text: str, mask: list[str] | None) -> str:
    """Mask a `--json` payload and re-render it with Python's own separators.

    The re-dump is asserted to reproduce the original bytes before masking, so
    the comparison stays a byte comparison of the whole document (key order,
    separators, number formatting) with only the named values replaced.
    """
    payload = json.loads(text)
    rendered = json.dumps(payload, ensure_ascii=False)
    if rendered != text.rstrip("\n"):
        raise SystemExit(
            "stdout is not `json.dumps` output; a masked byte case would be "
            f"comparing a re-rendered document:\n{text[:400]}"
        )
    return json.dumps(mask_payload(payload, mask), ensure_ascii=False)


def network_probe_env(env: dict[str, str]) -> "socket.socket | None":
    """Point the connectivity probe at a loopback listener.

    `check_network()` is the one environment check whose answer depends on the
    machine (and whose detail carries a measured latency). A listener makes the
    answer deterministically "online" on every runner; the detail is masked.

    The listener must be ACCEPTING for the whole run, not merely bound: the
    shipped engine prints an offline banner to STDOUT (even under `--json`) when
    the probe fails, so an offline runner makes the payload unparseable and the
    row cannot be masked at all. A background thread accepts and closes, so a
    connect always succeeds and the answer is "online" everywhere.
    """
    import socket
    import threading

    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(("127.0.0.1", 0))
    listener.listen(64)

    def accept_forever() -> None:
        while True:
            try:
                connection, _ = listener.accept()
            except OSError:
                return
            connection.close()

    threading.Thread(target=accept_forever, daemon=True).start()
    env["XPST_NETWORK_PROBE_HOST"] = "127.0.0.1"
    env["XPST_NETWORK_PROBE_PORT"] = str(listener.getsockname()[1])
    return listener


#: The port every `dead_endpoints` row points its provider hosts at.
#:
#: Port 1 is `tcpmux`, which nothing on a build runner listens on, so a connect
#: is refused immediately and identically everywhere — no packet leaves the
#: machine and no DNS lookup happens. A bound-but-unlistening ephemeral port
#: would work too, but it has to be injected per run; a fixed port keeps the
#: seeded `token_uri` and the environment in agreement without threading a
#: value through the fixture.
DEAD_ENDPOINT = "http://127.0.0.1:1"


def dead_endpoint() -> str:
    """The dead loopback base a `dead_endpoints` row pins every provider host to."""
    return DEAD_ENDPOINT


def dead_endpoint_env(env: dict[str, str]) -> None:
    """Point every provider host at [`DEAD_ENDPOINT`].

    `auth status` is the first command in the engine that opens a socket, and
    four of its rows reach one on BOTH sides:

    * `auth_status_graph_without_ig_id` — Python's `_graph_api_probe` calls
      `graph_api_url("me")` and the Rust probe calls the same host, so the row
      answered `HTTP 400` from the real Meta API on a networked machine and
      `All connection attempts failed` on an offline one. That is a fixture
      that only passed because the runner had a network.
    * `auth_status_disabled_expired`, `auth_status_enabled_expired` and
      `auth_status_future_expiry` — Python's `_get_service_direct` refreshes
      against the token document's `token_uri` before it calls `channels.list`,
      so a synthetic client id reached `oauth2.googleapis.com` for real.

    Pinning every host the two engines honour makes the answer a property of
    the engine rather than of the runner. The seeded token documents name
    `DEAD_ENDPOINT` as their `token_uri` for the same reason.
    """
    env["XPST_GRAPH_API_BASE"] = DEAD_ENDPOINT
    env["XPST_YOUTUBE_API_BASE"] = DEAD_ENDPOINT
    env["XPST_BLUESKY_SERVICE"] = DEAD_ENDPOINT
    env["XPST_X_API_BASE"] = DEAD_ENDPOINT


def engine_version(prefix: list[str]) -> str:
    """The version string the engine under test reports.

    The Python engine is asked through its own module; the Rust binary through
    ``--version`` (``xPST, version <v>``). A scenario that masks the engine's
    version must mask *that* engine's value, or the two engines would be
    compared against each other's number.
    """
    if len(prefix) > 1:
        import xpst

        return xpst.__version__
    proc = subprocess.run(
        [prefix[0], "--version"], capture_output=True, text=True, timeout=30
    )
    return proc.stdout.strip().rsplit(" ", 1)[-1]


def mask_stdout(text: str, scenario: dict, prefix: list[str]) -> str:
    """Mask named values inside a one-line ``json.dumps`` stdout.

    ``stdout`` mode compares the exact bytes, which is the only thing that
    catches a renderer regression — but a payload that carries a wall clock, a
    ``uuid4`` or the engine's own version cannot be pinned. So the document is
    parsed, the named values replaced, and re-rendered with Python's separators;
    the re-render is asserted to reproduce the original bytes first, so a
    renderer change fails here instead of being hidden by the mask.

    * ``mask`` — key names replaced with ``<TS>`` at any depth (the same rule
      the payload normaliser applies);
    * ``mask_stdout_keys`` — top-level keys replaced with ``<ENV>`` (a section
      that describes the installation rather than the engine);
    * ``mask_engine_version`` — the engine's own version literal replaced with
      ``<VERSION>``.
    """
    keys = scenario.get("mask") or []
    sections = scenario.get("mask_stdout_keys") or []
    version = scenario.get("mask_engine_version")
    if not keys and not sections and not version:
        return text

    stripped = text.strip()
    try:
        document = json.loads(stripped)
    except ValueError:
        # The shipped `run` prints an OFFLINE BANNER to stdout — even under
        # `--json` — when the connectivity probe fails, so the payload is the
        # tail of the stream rather than the whole of it. That banner is a fact
        # about the RUNNER, not about the engine, and the row pins the run's own
        # verdict; so the banner is stripped (and the fact recorded) rather than
        # the row failing on a machine whose loopback probe was refused.
        #
        # The same shape appears when the shipped engine's `setup_logging`
        # RichHandler block lands on stdout: a `tty` row merges the two streams,
        # and a `run` that reaches the publish path logs there. The block is the
        # named divergence (`strip_log_block`), so it is removed before the
        # payload is parsed — the payload itself is still compared byte for byte.
        if scenario.get("strip_log_block"):
            stripped = strip_log_block(stripped).strip()
            try:
                document = json.loads(stripped)
            except ValueError:
                document = None
        else:
            document = None
        if document is None:
            banner, _, tail = stripped.partition("\n{")
            if not banner or not tail:
                # Carry the exit code and stderr: an EMPTY stdout means the
                # engine died before it printed anything, and the traceback is
                # the only thing that says why.
                raise SystemExit(
                    f"scenario {scenario['name']}: stdout is not JSON, so it cannot be masked:\n"
                    f"  stdout: {text!r}\n"
                    f"  exit:   {scenario.get('_exit_code')}\n"
                    f"  stderr: {scenario.get('_stderr')!r}"
                )
            try:
                document = json.loads("{" + tail)
            except ValueError:
                raise SystemExit(
                    f"scenario {scenario['name']}: stdout is not JSON, so it cannot be masked:\n"
                    f"{text!r}"
                ) from None
            scenario.setdefault("_offline_banner", banner)
    rendered = json.dumps(document, default=str, ensure_ascii=False)
    # The comparison is against the PAYLOAD, not the whole stream: an offline
    # runner prepends the shipped engine's banner, which is a fact about the
    # runner rather than a renderer regression.
    payload_text = stripped.rsplit("\n", 1)[-1] if "\n{" in stripped else stripped
    if rendered != payload_text:
        raise SystemExit(
            f"scenario {scenario['name']}: stdout is not `json.dumps` output; "
            "masking would hide a renderer regression"
        )

    def walk(value):
        if isinstance(value, dict):
            return {
                key: ("<TS>" if key in keys else walk(item))
                for key, item in value.items()
            }
        if isinstance(value, list):
            return [walk(item) for item in value]
        return value

    document = walk(document)
    for key in sections:
        if isinstance(document, dict) and key in document:
            document[key] = "<ENV>"
    masked = json.dumps(document, default=str, ensure_ascii=False)
    if version:
        masked = masked.replace(json.dumps(engine_version(prefix)), '"<VERSION>"')
    return masked + "\n"


def hold_pidfile(config_dir: Path) -> "subprocess.Popen[bytes]":
    """Take the engine's pidfile lock in a child that outlives the command.

    The guard is an OS advisory lock, so the only honest way to prove it is to
    have a live holder: a child process takes `flock(LOCK_EX)` on
    `<config>/xpst.pid` and sleeps until the command under test has answered.
    The child is killed by the caller, so the lock is released by the kernel.

    The file is written with a dead pid on purpose — that is the shape the
    shipped `PidfileLock` warns about ("records dead pid but lock is held by a
    live instance") and still rejects, which is the behaviour being pinned.
    """
    import textwrap

    script = textwrap.dedent(
        """
        import fcntl, os, sys, time
        path = sys.argv[1]
        fd = os.open(path, os.O_CREAT | os.O_RDWR)
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        os.ftruncate(fd, 0)
        os.lseek(fd, 0, os.SEEK_SET)
        os.write(fd, b'{"pid": 1, "started_at": "2026-01-01T00:00:00"}')
        os.fsync(fd)
        sys.stdout.write("held\\n")
        sys.stdout.flush()
        time.sleep(120)
        """
    )
    config_dir.mkdir(parents=True, exist_ok=True)
    child = subprocess.Popen(
        [sys.executable, "-c", script, str(config_dir / "xpst.pid")],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    )
    assert child.stdout is not None
    child.stdout.readline()  # "held" — the lock is taken
    return child


def observe(scenario: dict, prefix: list[str]) -> dict:
    """Run one scenario against one engine and return what it answered."""
    # The profile base is PINNED to `/tmp` when it exists, because a `text` row
    # can carry a wrapped path (the pidfile refusal names the lock file, and
    # Rich wraps it at 80 columns). `tempfile.mkdtemp` honours `TMPDIR`, which is
    # `/tmp` on a CI runner and a long per-profile path on a developer box — a
    # different base length moves the wrap point and the row would drift for a
    # reason that has nothing to do with the engine. The Rust replay pins the
    # same base (`profile_root` in `crates/xpst-cli/tests/local_surface.rs`).
    base = "/tmp" if Path("/tmp").is_dir() else None
    profile = Path(tempfile.mkdtemp(prefix="xpst-observe-", dir=base))
    listener = None
    holder = None
    try:
        seed_profile(scenario, profile)
        env = env_for(scenario, profile)
        if scenario.get("network_probe"):
            listener = network_probe_env(env)
        if scenario.get("dead_endpoints"):
            dead_endpoint_env(env)
        if scenario.get("pidfile_held"):
            holder = hold_pidfile(config_dir_for(scenario, profile))
        # A scenario may narrow PATH (the `crontab` rows do, so the engine cannot
        # find a real crontab). That must not hide the engine itself, so resolve
        # the interpreter/binary to an absolute path before the child runs.
        resolved = shutil.which(prefix[0]) or prefix[0]
        command = [resolved, *prefix[1:], *argv_for(scenario, profile)]
        if scenario.get("tty"):
            # A `tty` row runs under a pseudo-terminal, because the shipped
            # engine auto-JSONs whenever stdout is a pipe (`json_option`'s
            # `_stdout_is_tty`). Without one, a "text mode" row would record the
            # JSON envelope instead of the text it claims to pin.
            #
            # `script -qec` allocates the pty and merges the child's stderr into
            # it, so the two streams arrive interleaved on one fd. The row
            # therefore compares `stdout` only, and `stderr` is empty by
            # construction — which is honest: a pty has one stream.
            #
            # A `timeout_s` row is a LOOP (`watch` never exits): the harness
            # kills it after the budget and records what it printed. The kill is
            # the harness's, not the engine's, so the row's exit code is the
            # signal's and the comparison is the text.
            try:
                proc = subprocess.run(
                    ["script", "-qec", " ".join(shlex.quote(part) for part in command), "/dev/null"],
                    cwd=str(profile) if scenario.get("cwd") == "PROFILE" else str(REPO),
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=scenario.get("timeout_s") or 180,
                )
                # `script` reports the child's exit status with `-e`; a pty also
                # translates `\n` to `\r\n`, which is the terminal's own doing
                # and not the engine's output.
                stdout = proc.stdout.replace("\r\n", "\n")
                stderr = ""
                returncode = proc.returncode
            except subprocess.TimeoutExpired as expired:
                # A `timeout_s` row is a LOOP: the harness kills it and records
                # what it printed. The kill is the harness's, so the exit code
                # is the signal's — the row's comparison is the text.
                stdout = (expired.stdout or b"").decode("utf-8", "replace").replace("\r\n", "\n")
                stderr = ""
                returncode = -9
        else:
            proc = subprocess.run(
                command,
                # A `cwd` scenario runs from the scratch profile so the config
                # path in the message is relative and therefore
                # machine-independent.
                cwd=str(profile) if scenario.get("cwd") == "PROFILE" else str(REPO),
                env=env,
                capture_output=True,
                text=True,
                timeout=180,
            )
            stdout = proc.stdout
            stderr = proc.stderr
            returncode = proc.returncode
        if scenario.get("normalize_clock"):
            stdout = normalize_clock(stdout)
            stderr = normalize_clock(stderr)
        payload = None
        if scenario["compare"] in ("json", "digest"):
            try:
                payload = normalize(
                    json.loads(stdout.strip()),
                    profile,
                    scenario.get("mask"),
                    scenario.get("mask_findings"),
                    scenario.get("mask_checks"),
                    scenario.get("mask_lines"),
                )
            except json.JSONDecodeError:
                payload = None
        backups = []
        if scenario.get("expect_backup"):
            backup_dir = profile / scenario.get("backup_dir", "backups")
            if backup_dir.is_dir():
                for entry in sorted(backup_dir.iterdir()):
                    backups.append(
                        {
                            "name": normalize_clock(entry.name),
                            "content": normalize(
                                entry.read_text(encoding="utf-8", errors="replace"),
                                profile,
                                scenario.get("mask"),
                            ),
                            "mode": oct(entry.stat().st_mode & 0o777),
                        }
                    )
        archives = {}
        for relative in scenario.get("files_zip", []):
            path = profile / relative
            if not path.exists():
                continue
            with zipfile.ZipFile(path) as archive:
                entries = {}
                for name in archive.namelist():
                    text = archive.read(name).decode("utf-8")
                    try:
                        value = json.loads(text)
                    except json.JSONDecodeError:
                        entries[name] = normalize(
                            text,
                            profile,
                            scenario.get("mask"),
                            scenario.get("mask_findings"),
                            scenario.get("mask_checks"),
                            scenario.get("mask_lines"),
                        )
                        continue
                    value = normalize(
                        value,
                        profile,
                        scenario.get("mask"),
                        scenario.get("mask_findings"),
                        scenario.get("mask_checks"),
                        scenario.get("mask_lines"),
                    )
                    # Sections whose content is a property of the Python
                    # installation rather than of the engine (a compiled binary
                    # has no interpreter, no pip packages and no posting-truth
                    # projection). The key is still compared; the value is not.
                    for key in scenario.get("mask_sections", []):
                        if isinstance(value, dict) and key in value:
                            value[key] = "<DIVERGENT>"
                    entries[name] = value
                archives[relative] = entries
        files = {}
        for relative in scenario.get("files", []):
            path = profile / relative
            if path.exists():
                # Read bytes and decode, not `read_text`: universal newlines
                # would turn the CSV export's `\r\n` terminators into `\n` and
                # the fixture would stop pinning the bytes `csv.writer` writes.
                text = normalize(
                    path.read_bytes().decode("utf-8"),
                    profile,
                    scenario.get("mask"),
                    scenario.get("mask_findings"),
                    scenario.get("mask_checks"),
                    scenario.get("mask_lines"),
                )
                files[relative] = mask_file_keys(text, scenario.get("mask_file_keys"))
        # Files whose content is random by design (the per-install Fernet
        # material). Presence, length and mode are the contract; the bytes are
        # not comparable between two runs of the *same* engine, let alone two
        # engines.
        present = {}
        for relative in scenario.get("files_present", []):
            path = profile / relative
            if not path.exists():
                present[relative] = None
                continue
            stat = path.stat()
            present[relative] = {
                "bytes": stat.st_size,
                "mode": f"0o{stat.st_mode & 0o777:o}",
            }
        scenario["_exit_code"] = returncode
        scenario["_stderr"] = stderr[-2000:]
        return {
            "exit_code": returncode,
            "payload": payload,
            "files": files,
            "backups": backups,
            # The scratch profile, so a row can read a file it did not declare
            # in `files` (the batch rows assert `state.json` was materialised).
            "profile": str(profile),
            "stdout": stdout,
            "stdout_normalized": mask_stdout(
                normalize(
                    stdout,
                    profile,
                    scenario.get("mask"),
                    scenario.get("mask_findings"),
                    scenario.get("mask_checks"),
                    scenario.get("mask_lines"),
                ),
                scenario,
                prefix,
            ),
            "stderr": stderr,
            # The profile path is normalized here too: a first-run command
            # prints `Created default config at <profile>/config.yaml` on
            # stderr, and a `text` row compares stderr — an unnormalized path
            # would pin this run's temp dir.
            "stderr_normalized": normalize(stderr, profile, scenario.get("mask")),
            "present": present,
            "archives": archives,
        }
    finally:
        if holder is not None:
            holder.kill()
            holder.wait(timeout=10)
        if listener is not None:
            listener.close()
        shutil.rmtree(profile, ignore_errors=True)


def digest(text: str) -> str:
    """FNV-1a 64-bit over the exact stdout.

    Dependency-free on purpose: this is a regression guard, not a security
    boundary, and the Rust test has to compute the same value without adding a
    hashing crate to the workspace.
    """
    value = 0xCBF29CE484222325
    for byte in text.encode("utf-8"):
        value ^= byte
        value = (value * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return f"{value:016x}"


def providers_summary(payload: dict) -> dict:
    """What a reader needs to see which behaviour a digest row covers."""
    return {
        "provider_mode": payload.get("provider_mode"),
        "providers": {item["name"]: item["state"] for item in payload.get("providers", [])},
        "destinations": {
            item["name"]: [item.get("provider_mode"), item.get("visible")]
            for item in payload.get("destinations", [])
        },
        "counts": {
            key: len(payload.get(key) or [])
            for key in (
                "sources",
                "destinations",
                "providers",
                "video_destinations",
                "messaging",
                "analytics",
            )
        },
    }


def program_name(text: str) -> str:
    """`python -m xpst` → `xpst`: the standing usage-error divergence.

    Click prints the invocation it was given, so the Python engine's usage
    errors say `Usage: python -m xpst post [OPTIONS]` while the Rust binary says
    `Usage: xpst post [OPTIONS]`. The program name is the only difference, and
    it is recorded in the ledger; normalising it keeps every other byte of the
    sentence compared.
    """
    return text.replace("python -m xpst", "xpst")


#: The instant a `window_clock` row is evaluated at: 2026-12-04T03:00Z.
#:
#: The harness pins `TZ=UTC`, so this is 03:00 local — OUTSIDE the 8:00-23:00
#: posting window, which is the branch that carries a `deferral` note. A row that
#: wants the other branch overrides `TZ` (see `post_dry_run_inside_window`, whose
#: `Etc/GMT-14` puts this instant at 17:00 — inside the window).
WINDOW_CLOCK = "2026-12-04T03:00:00Z"

#: An instant INSIDE the 08:00-23:00 posting window, for the batch rows.
#:
#: `run`, `watch`, `backfill` and `failures retry` all publish through the
#: composition root, which evaluates the posting window. A row captured at 03:00
#: records a deferral and the same row replayed at 09:00 does not — so these
#: rows pin the clock to 16:00 UTC (inside the window under the pinned `TZ=UTC`)
#: and record the instant, exactly as the `post` rows do.
BATCH_CLOCK = "2026-12-04T16:00:00Z"


def window_clock() -> str:
    """The epoch a `window_clock` row pins both engines' clocks to.

    The posting window is read off the wall clock, so a row that records a
    `deferral` note is only reproducible at a chosen instant: captured at 03:00
    it records the note, replayed at 09:00 the same command answers without one.
    Both engines honour `XPST_NOW_MS` (milliseconds since the Unix epoch) —
    Python's `anti_bot._get_local_time` and the Rust engine's
    `xpst_publish::now` — so the capture and the replay pin the same instant and
    the row records it, which is what stops a replay from silently drifting.
    """
    from datetime import datetime

    return str(
        int(datetime.fromisoformat(WINDOW_CLOCK.replace("Z", "+00:00")).timestamp() * 1000)
    )


def batch_clock() -> str:
    """The epoch the batch rows pin both engines' clocks to (inside the window)."""
    from datetime import datetime

    return str(
        int(datetime.fromisoformat(BATCH_CLOCK.replace("Z", "+00:00")).timestamp() * 1000)
    )


def run_scenario(scenario: dict, python: str) -> dict:
    observed = observe(scenario, [python, "-m", "xpst"])
    profile = Path(observed["profile"])
    # A row that pins a file's ABSENCE is a NEGATIVE assertion, so it cannot be
    # captured from a run that wrote it: the shipped engine is the oracle, and a
    # row whose oracle disagrees with the claim is a row that would pin the
    # defect. The capture therefore records the absence and the replay asserts
    # it — the same shape `files_absent` uses for `schedule.json`.
    if scenario.get("files_absent_after"):
        written = [
            name for name in scenario["files_absent_after"] if (profile / name).exists()
        ]
        if written:
            raise SystemExit(
                f"scenario {scenario['name']}: the shipped engine wrote {written}, so the "
                "row's `files_absent_after` claim is false — fix the row, not the engine"
            )
    record = {
        "name": scenario["name"],
        "argv": scenario["argv"],
        "seed": scenario["seed"],
        "compare": scenario["compare"],
        "exit_code": observed["exit_code"],
    }
    if scenario.get("seed_json"):
        record["seed_json"] = scenario["seed_json"]
    if scenario.get("substitutions"):
        record["substitutions"] = scenario["substitutions"]
    if scenario.get("sqlite"):
        record["sqlite"] = scenario["sqlite"]
    if scenario.get("env"):
        record["env"] = scenario["env"]
    if scenario.get("config_dir"):
        record["config_dir"] = scenario["config_dir"]
    if scenario.get("cwd"):
        record["cwd"] = scenario["cwd"]
    if scenario.get("backup_dir"):
        record["backup_dir"] = scenario["backup_dir"]
    if scenario.get("mask"):
        record["mask"] = scenario["mask"]
    if scenario.get("mask_findings"):
        record["mask_findings"] = scenario["mask_findings"]
    if scenario.get("mask_checks"):
        record["mask_checks"] = scenario["mask_checks"]
    if scenario.get("mask_lines"):
        record["mask_lines"] = scenario["mask_lines"]
    if scenario.get("mask_file_keys"):
        record["mask_file_keys"] = scenario["mask_file_keys"]
    if scenario.get("executable"):
        record["executable"] = scenario["executable"]
    if scenario.get("binary"):
        record["binary"] = scenario["binary"]
    if scenario.get("network_probe"):
        record["network_probe"] = True
    if scenario.get("pidfile_held"):
        record["pidfile_held"] = True
    if scenario.get("tty"):
        record["tty"] = True
    if scenario.get("timeout_s"):
        # A LOOP row (`watch`): the harness kills it after the budget and
        # records what it printed, so the replay must do the same.
        record["timeout_s"] = scenario["timeout_s"]
    if scenario.get("dead_endpoints"):
        record["dead_endpoints"] = True
    if scenario.get("allow_nonzero"):
        record["allow_nonzero"] = True
    if scenario.get("credential"):
        record["credential"] = scenario["credential"]
    if scenario.get("credential_json"):
        record["credential_json"] = scenario["credential_json"]
    if scenario.get("files"):
        missing = [name for name in scenario["files"] if name not in observed["files"]]
        if missing:
            raise SystemExit(
                f"scenario {scenario['name']}: declared file(s) {missing} were not written; "
                "a row that records a state store must not silently drop it"
            )
        record["files"] = observed["files"]
    if scenario.get("files_absent"):
        # The negative assertion: a batch command that DEFERS writes a
        # `schedule.json` the shipped engine never writes. The row records the
        # absence so the replay asserts it too.
        written = [name for name in scenario["files_absent"] if name in observed["files"]]
        if written:
            raise SystemExit(
                f"scenario {scenario['name']}: {written} were written but the row pins "
                "their absence"
            )
        record["files_absent"] = scenario["files_absent"]
    if scenario.get("files_absent_after"):
        # The batch commands materialise `state.json` on every attempt (the
        # shipped `post_manual`/`post_text` end with `self.state.save()`), so a
        # row that seeds one must see it CHANGED and a row that seeds none must
        # see it written. Leaving the seed untouched was the defect, and no batch
        # row recorded `state.json` at all, so nothing could see it.
        #
        # The capture already refused a row whose oracle wrote the file, so this
        # half only records the claim; the replay asserts it.
        record["files_absent_after"] = scenario["files_absent_after"]
        # The seed's own bytes, so the replay can prove the file CHANGED rather
        # than merely existing. A row that seeds nothing records no seed.
        record["seed_after"] = {
            name: scenario["seed"][name]
            for name in scenario["files_absent_after"]
            if name in scenario["seed"]
        }
    if scenario.get("files_present"):
        missing = [name for name, value in observed["present"].items() if value is None]
        if missing:
            raise SystemExit(
                f"scenario {scenario['name']}: {missing} were not written; the row pins "
                "their presence, length and mode"
            )
        record["files_present"] = observed["present"]
    if scenario.get("files_zip"):
        record["files_zip"] = observed["archives"]
    if scenario.get("mask_sections"):
        record["mask_sections"] = scenario["mask_sections"]
    if scenario.get("mask_stdout_keys"):
        record["mask_stdout_keys"] = scenario["mask_stdout_keys"]
    if scenario.get("mask_engine_version"):
        record["mask_engine_version"] = True
    if "snapshot_epoch" in scenario:
        record["snapshot_epoch"] = scenario["snapshot_epoch"]
    if scenario["compare"] == "divergence":
        record["rust_exit_code"] = scenario["rust_exit_code"]
        record["why"] = scenario["why"]
        return record
    if scenario["compare"] == "stdout":
        if scenario.get("mask"):
            record["stdout"] = masked_stdout(
                observed["stdout_normalized"], scenario["mask"]
            )
        else:
            record["stdout"] = observed["stdout_normalized"]
        if scenario.get("strip_log_block"):
            # A `tty` row merges the two streams, so the shipped engine's
            # `setup_logging` RichHandler block arrives interleaved with the
            # command's own lines. The block is the named divergence (the Rust
            # CLI has no logging subsystem); removing it keeps the command's own
            # output a byte comparison.
            record["stdout"] = strip_log_block(record["stdout"])
            record["strip_log_block"] = True
        if scenario.get("batch_clock"):
            # The batch rows publish through the composition root, which
            # evaluates the posting window. `BATCH_CLOCK` is inside 08:00-23:00
            # so the row records a publish rather than a deferral, and the
            # instant is recorded so the replay pins the same one.
            record["window_clock"] = batch_clock()
        elif scenario.get("window_clock"):
            # The instant the row was captured at, so the replay pins the same
            # clock instead of trusting the runner's hour. The `deferral` note
            # stays in the recorded bytes: with the clock pinned it is
            # deterministic, so the byte comparison covers the note itself
            # (including the paused shape) rather than masking it away.
            pinned = scenario["window_clock"]
            record["window_clock"] = pinned if isinstance(pinned, str) else window_clock()
        return record
    if scenario["compare"] == "text":
        # The config-error path is Rich text on stdout plus a RichHandler block
        # on stderr, even under `--json`; both are the expectation.
        #
        # The program name is the ledger's standing usage-error divergence: the
        # Rust binary is `xpst` where Click prints `python -m xpst`. Normalising
        # it here (and in `local_surface.rs`) keeps the rest of the sentence a
        # byte comparison instead of a substring match.
        stdout_text = observed["stdout_normalized"]
        if scenario.get("strip_log_block"):
            # A `tty` row has ONE stream, so the shipped engine's log block
            # arrives interleaved with the command's own lines. Removing it
            # keeps the command's output a byte comparison; the block itself is
            # the named divergence.
            stdout_text = strip_log_block(stdout_text)
        if scenario.get("strip_table"):
            # The shipped text mode renders a Rich table; the Rust CLI prints
            # plain lines. The table is the named divergence, so it is removed
            # and the banner/verdict lines are still compared exactly.
            stdout_text = strip_table(stdout_text)
        record["stdout"] = program_name(stdout_text)
        record["stderr"] = program_name(observed["stderr_normalized"])
        if scenario.get("strip_log_block"):
            record["strip_log_block"] = True
        if scenario.get("strip_table"):
            record["strip_table"] = True
        if scenario.get("mask_stderr"):
            # A `mask_stderr` row records the stderr block as `<DIVERGENT>` and
            # names why. It is for the one shape the Rust engine genuinely does
            # not have: the shipped `setup_logging` RichHandler block, which the
            # Rust CLI does not run (it has no logging subsystem). The stdout
            # bytes — the command's own answer — are still compared exactly.
            record["stderr"] = "<DIVERGENT>"
            record["stderr_divergence"] = scenario["mask_stderr"]
        if scenario.get("normalize_clock"):
            record["normalize_clock"] = True
        if scenario.get("batch_clock"):
            record["window_clock"] = batch_clock()
        if scenario.get("expect_backup"):
            record["backups"] = observed["backups"]
        return record
    if scenario["compare"] == "digest":
        if observed["payload"] is None:
            raise SystemExit(
                f"scenario {scenario['name']}: stdout is not JSON:\n"
                f"{observed['stdout']}\n{observed['stderr']}"
            )
        record["stdout_digest"] = digest(observed["stdout_normalized"])
        record["stdout_bytes"] = len(observed["stdout_normalized"].encode("utf-8"))
        record["summary"] = providers_summary(observed["payload"])
        return record
    if scenario["compare"] == "json":
        if observed["payload"] is None:
            raise SystemExit(
                f"scenario {scenario['name']}: stdout is not JSON:\n"
                f"{observed['stdout']}\n{observed['stderr']}"
            )
        record["stdout_json"] = observed["payload"]
    return record


def files_differ(expected: dict, actual: dict) -> bool:
    """Compare written files: YAML byte-for-byte, JSON structurally.

    A JSON object is unordered, and the Rust engine writes `state.json` with
    sorted keys where Python preserves the order it read — a difference no
    reader can observe. The values, types and array order are still compared.
    """
    if set(expected) != set(actual):
        return True
    for name, want in expected.items():
        got = actual[name]
        if want == got:
            continue
        try:
            if json.loads(want) == json.loads(got):
                continue
        except (TypeError, ValueError):
            pass
        return True
    return False


def compare_scenarios(python: str, binary: str) -> int:
    """Run both engines over every scenario and diff them, live.

    This is the same comparison the fixture encodes, performed directly so CI
    catches a Python-side change the moment it lands rather than at the next
    fixture refresh.
    """
    mismatches: list[str] = []
    for scenario in SCENARIOS:
        name = scenario["name"]
        expected = observe(scenario, [python, "-m", "xpst"])
        actual = observe(scenario, [binary])
        mode = scenario["compare"]
        # A Python-side failure is the one thing the diff cannot explain on its
        # own: the payload is null and the files are untouched, which reads the
        # same whether the command is unimplemented or the environment is
        # missing a dependency. Carry the engine's own stderr into the report.
        python_failed = expected["exit_code"] != 0 and expected["stderr"].strip()

        # Written files are behaviour for every mode that records them, not just
        # for `json`. `divergence` rows are the exception: the engines are
        # expected to differ there, so a file comparison would contradict the
        # row's own reason.
        if mode != "divergence":
            if files_differ(expected["files"], actual["files"]):
                mismatches.append(
                    f"{name}: written files differ\n  python: {json.dumps(expected['files'])}\n"
                    f"  rust:   {json.dumps(actual['files'])}"
                )
            if expected["archives"] != actual["archives"]:
                mismatches.append(
                    f"{name}: written archives differ\n"
                    f"  python: {json.dumps(expected['archives'])}\n"
                    f"  rust:   {json.dumps(actual['archives'])}"
                )
            if expected["present"] != actual["present"]:
                mismatches.append(
                    f"{name}: random-content files differ\n"
                    f"  python: {json.dumps(expected['present'])}\n"
                    f"  rust:   {json.dumps(actual['present'])}"
                )

        if mode == "json":
            if actual["payload"] is None:
                mismatches.append(
                    f"{name}: rust stdout is not JSON\n  {actual['stdout']}\n  {actual['stderr']}"
                )
                continue
            if expected["exit_code"] != actual["exit_code"]:
                mismatches.append(
                    f"{name}: exit {expected['exit_code']} (python) != "
                    f"{actual['exit_code']} (rust)"
                )
            if expected["payload"] != actual["payload"]:
                mismatches.append(
                    f"{name}: payload differs\n  python: {json.dumps(expected['payload'])}\n"
                    f"  rust:   {json.dumps(actual['payload'])}"
                )
        elif mode == "digest":
            if expected["exit_code"] != actual["exit_code"]:
                mismatches.append(
                    f"{name}: exit {expected['exit_code']} (python) != "
                    f"{actual['exit_code']} (rust)"
                )
            want = digest(expected["stdout_normalized"])
            got = digest(actual["stdout_normalized"])
            if want != got:
                mismatches.append(
                    f"{name}: stdout digest {want} (python) != {got} (rust)\n"
                    f"  python: {expected['stdout_normalized'][:400]}\n"
                    f"  rust:   {actual['stdout_normalized'][:400]}"
                )
        elif mode == "stdout":
            if expected["exit_code"] != actual["exit_code"]:
                mismatches.append(
                    f"{name}: exit {expected['exit_code']} (python) != "
                    f"{actual['exit_code']} (rust)"
                )
            mask = scenario.get("mask")
            want = (
                masked_stdout(expected["stdout_normalized"], mask)
                if mask
                else expected["stdout_normalized"]
            )
            got = (
                masked_stdout(actual["stdout_normalized"], mask)
                if mask
                else actual["stdout_normalized"]
            )
            if want != got:
                mismatches.append(
                    f"{name}: stdout differs\n  python: {want!r}\n  rust:   {got!r}"
                )
        elif mode == "text":
            # A `timeout_s` row is a LOOP the harness kills, so the exit code is
            # the signal's and is not a property of the engine; the text is.
            if not scenario.get("timeout_s") and expected["exit_code"] != actual["exit_code"]:
                mismatches.append(
                    f"{name}: exit {expected['exit_code']} (python) != "
                    f"{actual['exit_code']} (rust)"
                )
            # The program name is the ledger's standing usage-error divergence
            # (`python -m xpst` vs `xpst`); `run_scenario` normalises it into the
            # fixture, so the live comparison must normalise it too or every
            # usage-error row reports a difference that is already recorded.
            want_stdout = program_name(expected["stdout_normalized"])
            got_stdout = program_name(actual["stdout_normalized"])
            if scenario.get("strip_log_block"):
                # A `tty` row has ONE stream, so the shipped engine's log block
                # arrives interleaved with the command's own lines. The Rust CLI
                # has no logging subsystem, so the block is a named divergence —
                # removed here exactly as `run_scenario` and the Rust replay do.
                want_stdout = strip_log_block(want_stdout)
                got_stdout = strip_log_block(got_stdout)
            if scenario.get("strip_table"):
                # The shipped text mode renders a Rich table; the Rust CLI
                # prints plain lines. Removed here exactly as `run_scenario` and
                # the Rust replay do.
                want_stdout = strip_table(want_stdout)
                got_stdout = strip_table(got_stdout)
            if want_stdout != got_stdout:
                mismatches.append(
                    f"{name}: stdout differs\n  python: {want_stdout!r}\n"
                    f"  rust:   {got_stdout!r}"
                )
            want_stderr = program_name(expected["stderr_normalized"])
            got_stderr = program_name(actual["stderr_normalized"])
            if scenario.get("mask_stderr"):
                # The row names its own divergence; the stdout bytes above are
                # still compared exactly.
                want_stderr = "<DIVERGENT>"
                got_stderr = "<DIVERGENT>"
            if want_stderr != got_stderr:
                mismatches.append(
                    f"{name}: stderr differs\n  python: {want_stderr!r}\n"
                    f"  rust:   {got_stderr!r}"
                )
            if expected["backups"] != actual["backups"]:
                mismatches.append(
                    f"{name}: backups differ\n  python: {json.dumps(expected['backups'])}\n"
                    f"  rust:   {json.dumps(actual['backups'])}"
                )
        elif mode == "exit":
            if expected["exit_code"] != actual["exit_code"]:
                mismatches.append(
                    f"{name}: exit {expected['exit_code']} (python) != "
                    f"{actual['exit_code']} (rust)"
                )
        elif mode == "divergence":
            if actual["exit_code"] != scenario["rust_exit_code"]:
                mismatches.append(
                    f"{name}: rust exit {actual['exit_code']}, recorded "
                    f"{scenario['rust_exit_code']}"
                )
            if expected["exit_code"] == actual["exit_code"]:
                mismatches.append(
                    f"{name}: recorded as a divergence but both engines exit {actual['exit_code']}"
                )
        else:
            mismatches.append(f"{name}: unknown compare mode `{mode}`")

        if python_failed and mismatches and mismatches[-1].startswith(f"{name}:"):
            tail = expected["stderr"].strip().splitlines()[-12:]
            mismatches.append(
                f"{name}: python exited {expected['exit_code']}, stderr:\n"
                + "\n".join(f"    {line}" for line in tail)
            )

    if mismatches:
        print(f"{len(mismatches)} mismatch(es) across {len(SCENARIOS)} scenarios:")
        for mismatch in mismatches:
            print(f"  - {mismatch}")
        return 1
    print(f"local surface: {len(SCENARIOS)} scenarios match between the Python and Rust engines")
    return 0


def main() -> None:
    python = os.environ.get("XPST_PYTHON") or sys.executable
    # The plugin rows are Python code, so the fixture records the inventory the
    # shipped `PluginManager` produced for the seeded files; the stand-in
    # interpreter replays it for the Rust engine.
    materialize_plugin_probes()
    if "--check-with" in sys.argv:
        index = sys.argv.index("--check-with")
        try:
            binary = str(Path(sys.argv[index + 1]).resolve())
        except IndexError:
            raise SystemExit("--check-with needs the path to the rust binary")
        raise SystemExit(compare_scenarios(python, binary))

    records = [run_scenario(scenario, python) for scenario in SCENARIOS]
    if not records:
        raise SystemExit("refusing to write an empty fixture")
    for record in records:
        if (
            record["compare"] in ("json", "digest", "text")
            and record["exit_code"] != 0
            and not record.get("allow_nonzero")
        ):
            raise SystemExit(
                f"scenario {record['name']} exited {record['exit_code']}; "
                "a capturing failure must not be recorded as behaviour"
            )
        if record["compare"] == "divergence" and record["exit_code"] == record["rust_exit_code"]:
            raise SystemExit(
                f"scenario {record['name']} is recorded as a divergence but both engines "
                f"exit {record['exit_code']}; the note is stale"
            )
    payload = {
        "schema_version": 1,
        "captured_from": {"repo": "TysAIs/xPST", "source": "src/xpst/cli.py"},
        "environment": PINNED_ENV,
        "note": (
            "Captured by running the shipped Python CLI against scratch profiles. "
            "`environment` is the block both engines are run under (a scenario's "
            "`env` overrides it); scheduled_time values carry an explicit offset "
            "plus a timezone field so the local rendering is machine-independent, "
            "and an entry without one renders in the pinned TZ; snapshot "
            "modified_at is stripped and its epoch recorded instead."
        ),
        "environment": PINNED_ENVIRONMENT,
        "scenario_count": len(records),
        "scenarios": records,
    }
    FIXTURE.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {FIXTURE} ({len(records)} scenarios)")


if __name__ == "__main__":
    main()
