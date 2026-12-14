//! The one list of commands whose behaviour has moved to the Rust engine.
//!
//! `dispatch` consults this table instead of matching on strings. A command is
//! either in this table (and therefore implemented, with a handler the compiler
//! requires) or it is answered by [`crate::not_implemented`].
//!
//! Adding an entry is the whole act of implementing a command. The generated
//! ledger (`docs/technical/rust-parity-ledger.md`) and its test
//! (`tests/parity_ledger.rs`) were removed with the parity harness in M0.2, so
//! this table is now the only record of what has moved.

use std::io::Write;

use clap::ArgMatches;

use crate::{commands, GlobalOptions};

/// A command handler: global options, the leaf's parsed arguments, and the two
/// output streams.
pub type Handler = fn(&GlobalOptions, Option<&ArgMatches>, &mut dyn Write, &mut dyn Write) -> i32;

/// One implemented command.
pub struct ImplementedCommand {
    /// Space-joined command path, as in the parity manifest.
    pub path: &'static str,
    /// The crate that owns the behaviour (the CLI entry is always `xpst-cli`).
    pub owner: &'static str,
    /// What the implementer verified, in one sentence.
    ///
    /// These were the parity ledger's "notes" column. The ledger and the harness
    /// that re-captured the Python side were removed in M0.2, so a note that says
    /// a payload was "byte-compared with the Python CLI" records a comparison made
    /// while the harness existed; the frozen fixtures and this crate's own tests
    /// are what hold the behaviour now. The same goes for a note that names a
    /// scenario from the deleted `local_surface.json` / `mcp_stdio.json` — those
    /// names are cited in the past tense, and where a surviving test holds the
    /// behaviour it is named instead. Nothing reads the text at runtime — the
    /// table's own test only requires it to be non-empty.
    pub note: &'static str,
    pub handler: Handler,
}

/// Every implemented command, in manifest order.
pub const IMPLEMENTED: &[ImplementedCommand] = &[
    implemented(
        "config show",
        "xpst-config",
        "Masked YAML/JSON document; byte-compared with the Python output.",
        config_show,
    ),
    implemented(
        "byo clear",
        "xpst-auth",
        "Deletes the stored app pair and clears the config mirror; payload byte-compared with the Python CLI (the config file is edited in place, not rewritten from the model).",
        byo_clear,
    ),
    implemented(
        "byo set",
        "xpst-auth",
        "Validates the app id/secret with Python's two patterns, stores the pair in the Fernet credential store, mirrors the id into `accounts.<platform>` and reports the masked `byo status` view; payload byte-compared with the Python CLI (the config file is edited in place, not rewritten from the model).",
        byo_set,
    ),
    implemented(
        "byo status",
        "xpst-auth",
        "Reads the Fernet credential store the Python engine writes (scrypt + AES-128-CBC + HMAC-SHA256) and the config/env fallbacks; payload byte-compared with the Python CLI.",
        byo_status,
    ),
    implemented(
        "capabilities",
        "xpst-provider",
        "Serves the capability document captured from `xpst.content.capability_document()`; the payload used to be diffed against a live `python -m xpst capabilities --json` by the local-surface check, which was removed with the parity harness in M0.2, so the resource is frozen with the Python tree.",
        capabilities,
    ),
    implemented(
        "chat platforms",
        "xpst-provider",
        "Readiness rows from the captured chat read-path registry plus the config channels and the YouTube token check; payload byte-compared with the Python CLI (checked_at masked).",
        chat_platforms,
    ),
    implemented(
        "config export",
        "xpst-config",
        "Writes the masked (or `--raw`) document with a PyYAML-identical emitter; payload and file byte-compared with the Python CLI.",
        config_export,
    ),
    implemented(
        "config fix",
        "xpst-config",
        "Detects the same five defects and reports `fixes_applied`/`details`; payload byte-compared with the Python CLI.",
        config_fix,
    ),
    implemented(
        "config import",
        "xpst-config",
        "Merge/replace with the same deep-merge, diff and validation rules; payload byte-compared with the Python CLI.",
        config_import,
    ),
    implemented(
        "config set",
        "xpst-config",
        "Dotted-key set with Python's bool/int/float/str parsing; payload and file byte-compared with the Python CLI.",
        config_set,
    ),
    implemented(
        "config validate",
        "xpst-config",
        "`{valid, checks}` payload with the schema checks; exit 2 on a blocker. Python also checks the download/log directories, credential files and rate limits, so the check list differs by design (see the deviations).",
        config_validate,
    ),
    implemented(
        "media status",
        "xpst-media",
        "Resolution order (env → PATH → system dirs → fetched) and the `env`/`system`/`fetched`/`missing` vocabulary of `media_binary_status()`; payload byte-compared with the Python CLI.",
        media_status,
    ),
    implemented(
        "messenger status",
        "xpst-provider",
        "Config + credential-presence payload (masked token preview, reply-rule count, comment platforms) read from the encrypted store with the config fallback, including the `XPST_MESSENGER_REPLY_RULES`/`XPST_MESSENGER_COMMENT_PLATFORMS` overrides and the raw `page_id`/`webhook_path`/`comment_platforms` values `config set` writes as numbers; payload byte-compared with the Python CLI.",
        messenger_status,
    ),
    implemented(
        "providers",
        "xpst-provider",
        "Captured registry manifests plus the ported canonical role catalog and per-destination `provider_mode`/`visible`, with Python's legacy `.crosspstr` path fix, config-directory rebase and `str()` coercion of numeric `provider_mode`/`auth_mode`; payload byte-compared with the Python CLI on pristine, configured, community-mode, legacy-path, `--config` and `config set`-shaped profiles.",
        providers,
    ),
    implemented(
        "doctor",
        "xpst-cli",
        "Local-only diagnostics; live probes are P1 (the report says so), so the payload differs from Python's live report by design (see the deviations).",
        doctor,
    ),
    implemented(
        "refresh-tokens",
        "xpst-auth",
        "The bounded refresh job (`token_refresh`): which platforms are due (expiry inside the 15-minute lead window, or a live badge of `expiring`), the exponential backoff with its wall-clock deadline, the credential redactor, and the 0600 `token_refresh.json` report — all byte-compared against a capture of the shipped module (`xtask/scripts/capture_refresh_tokens.py`, removed with the parity harness in M0.2). The three drivers are the shipped endpoints (Google token, Threads long-lived exchange, TikTok Content Posting refresh); an unconfigured profile produces the shipped `ValueError` sentence without a request. Text mode renders plain lines instead of Rich markup (`--json` is the parity surface), and `refreshed_at` is stamped from the injected clock so a test can pin it.",
        refresh_tokens,
    ),
    implemented(
        "auth",
        "xpst-auth",
        "The live authentication report (`_show_auth_status` → `collect_live_auth_status`): the credential store's keys, the canonical per-provider table with its truthful badge, the quota remaining, the forward-looking credential watchdog and the `--refresh` half. The verdicts come from a live `ProbeSource` over `xpst-verify`'s identity requests — one request per platform, no retries, no token refresh — so a credentialed provider is proven rather than assumed; a credential shape the read-only endpoint cannot use (a browser cookie session) is `unsupported`, and a provider with no identity endpoint keeps the honest `unverified` placeholder. A DISABLED provider that still holds a credential is probed read-only and records `details.stored_credential`, which is what the watchdog's `disabled_but_dead` bucket and the `; disabled but holding a dead credential: …` clause of `summary_line` are built from. Instagram's Graph branch probes `/me` with the token alone (the ig id is a posting requirement, not a status one) and carries `account_type`/`account_type_source`. Payload byte-compared with the Python CLI over six profiles — no credentials, one platform configured, a failing probe, a disabled provider with a dead stored credential, a browser cookie session, and a Graph token with no ig id — and the MCP tool's document over a seventh. Text mode renders plain lines instead of Rich's table (`--json` is the parity surface).",
        auth_status,
    ),
    implemented(
        "health",
        "xpst-surface",
        "The connectivity report: sources, the canonical auth table, circuit breakers, state statistics, quotas, stored-session ages, the persisted cooldown view and the network probe; payload byte-compared with the Python CLI over a no-credential, a one-platform and a failing-probe profile. A provider that HOLDS a credential is reported `unverified` (probe class `unverified`, badge `unknown`) rather than probed — the Rust engine has no live transport yet, and inventing a verdict is the bug this surface exists to prevent.",
        health,
    ),
    implemented(
        "version",
        "xpst-cli",
        "Rust engine identity (`version`, `engine`, `phase`, `commit`); `--version` matches Click's shape. Python's dependency list has no Rust equivalent, so the payload differs by design (see the deviations).",
        version,
    ),
    implemented(
        "status",
        "xpst-state",
        "Statistics payload byte-compared with `get_statistics()` on captured fixtures — Python's `json.dumps` separators and insertion order, including the state file's own platform order.",
        status,
    ),
    implemented(
        "schedule add",
        "xpst-state",
        "The add-time route resolution (`build_route_plan` with readiness off) and the persisted entry: `--text`/FILE/`--caption-for`/caption-cap/date validation in Python's order, the resolved destinations stored verbatim, the UTC `scheduled_time` plus the entry's own zone, and the `json.dump(indent=2, ensure_ascii=False)` store write under the same `.schedule.lock`; payload and `schedule.json` byte-compared with the Python CLI.",
        schedule_add,
    ),
    implemented(
        "schedule list",
        "xpst-state",
        "Entries, pause marker and paused snapshots, byte-compared with `schedule_list --json` (store key order preserved, `scheduled_time_local` appended last).",
        schedule_list,
    ),
    implemented(
        "schedule pause",
        "xpst-state",
        "Writes the same `schedule.paused.json` marker (0600, `json.dumps(indent=2)`) under the same `.schedule.lock`; payload byte-compared with the Python CLI.",
        schedule_pause,
    ),
    implemented(
        "schedule resume",
        "xpst-state",
        "Removes only the pause marker (snapshots survive) and reports `was_paused`; payload byte-compared with the Python CLI.",
        schedule_resume,
    ),
    implemented(
        "failures list",
        "xpst-state",
        "Dead-letter rows with status/resolved/age_hours, byte-compared with `failures_list --json`.",
        failures_list,
    ),
    implemented(
        "generate caption",
        "xpst-core",
        "The deterministic caption generator (`generate_caption_deterministic`): sentence split, keyword hashtags, three variants and Python's per-platform truncation; payload byte-compared with the Python CLI. The LLM path is not ported, so a configured `XPST_KB_LLM_ENABLED` endpoint is a named divergence.",
        generate_caption,
    ),
    implemented(
        "generate ideas",
        "xpst-core",
        "The deterministic idea templates (`generate_ideas_deterministic`) with the shipped rotation, and the payload echoing the raw `--topic`; payload byte-compared with the Python CLI. The LLM path is not ported (named divergence).",
        generate_ideas,
    ),
    implemented(
        "failures clear",
        "xpst-state",
        "Clears the dead-letter queue through the same tolerant loader `status` uses (v1 migration included) and writes Python's `json.dump` separators, keeping `errors: {}` for the per-video form; payload byte-compared with the Python CLI (written keys keep the read order).",
        failures_clear,
    ),
    implemented(
        "state export",
        "xpst-state",
        "Validates `state.json` as JSON and copies it byte-for-byte (mode preserved); payload and exported file byte-compared with the Python CLI.",
        state_export,
    ),
    implemented(
        "state import",
        "xpst-state",
        "Validates `posted_videos`, backs the current file up as `state.json.pre-import-<stamp>` and copies the source in; payload and resulting `state.json` byte-compared with the Python CLI. An explicit `n` at the prompt exits 0 with empty stderr (Click's `confirm()` returns False); only EOF aborts with `Aborted!` and exit 1.",
        state_import,
    ),
    implemented(
        "state backup",
        "xpst-state",
        "Snapshots `state.json` into `backups/state-<stamp>.json` with `--keep` rotation and the same `retained` count; payload byte-compared with the Python CLI. `--keep` is Click's int conversion, so a non-integer is a usage error (exit 2, empty stdout) rather than a silent default.",
        state_backup,
    ),
    implemented(
        "quota",
        "xpst-state",
        "Per-platform usage ledger with config-derived limits, midnight/hourly resets, the YouTube `videos.insert` bucket block and `auth_mode`; payload byte-compared with the Python CLI on default, seeded and config-limited profiles.",
        quota,
    ),
    implemented(
        "logs",
        "xpst-cli",
        "Last 50 lines of `monitoring.log_file` (expanded the way `_expand_paths` expands it) and the `No log file found` payload; byte-compared with the Python CLI.",
        logs,
    ),
    implemented(
        "devices",
        "xpst-auth",
        "Paired-device rows newest-first with the token hash removed, and `--revoke` writing the same `devices.json` (sorted keys, indent 2, 0600); payload byte-compared with the Python CLI.",
        devices,
    ),
    implemented(
        "diagnostics",
        "xpst-cli",
        "The redacted support bundle: `diagnostics.json` + `README.txt` in a ZIP, with the shipped path/secret redaction, the config snapshot, the readiness report, the credential key list, the state summary and the redacted log tail byte-compared against the Python bundle. `system`, `dependencies`, `updates` and `providers` are named divergences (a compiled engine has no Python runtime, no pip packages and no `posting_truth` projection).",
        diagnostics,
    ),
    implemented(
        "pair",
        "xpst-auth",
        "Issues a one-time pairing code (or the `--code` one) with the same alphabet, hashing, TTL floor and `devices.json` shape; payload byte-compared with the Python CLI on a fixed code. `--ttl 0` is falsy in Python and means the 600 s default (not the 30 s floor), and a non-integer `--ttl` is a usage error (exit 2).",
        pair,
    ),
    implemented(
        "stream destinations",
        "xpst-provider",
        "The ingest-path registry plus per-platform key presence and fetch readiness (YouTube token, Twitch/Kick app credentials, Facebook page token) read from the encrypted store; payload byte-compared with the Python CLI.",
        stream_destinations,
    ),
    implemented(
        "stream app-credentials",
        "xpst-provider",
        "Stored app-credential state (masked) and the registration steps for Twitch/Kick, with `--clear`; payload byte-compared with the Python CLI.",
        stream_app_credentials,
    ),
    implemented(
        "stream set-key",
        "xpst-provider",
        "Validates the destination and writes it to the Fernet credential store under `stream_destination_<platform>`; payload byte-compared and the stored entry read back by the Python engine.",
        stream_set_key,
    ),
    implemented(
        "stream clear-key",
        "xpst-provider",
        "Deletes `stream_destination_<platform>` from the credential store and reports `removed`; payload byte-compared with the Python CLI.",
        stream_clear_key,
    ),
    implemented(
        "stream relay-config",
        "xpst-provider",
        "Renders the MediaMTX relay YAML from the stored destinations (keys included on stdout, key-free summary with `--output`); payload and written file byte-compared with the Python CLI. `--rtmp-port` is Click's int conversion, so a non-integer is a usage error (exit 2) instead of a fallback to 1935.",
        stream_relay_config,
    ),
    implemented(
        "bio",
        "xpst-cli",
        "Public and editor URLs with the dashboard API token read from the credential store and masked unless `--reveal`; payload byte-compared with the Python CLI on a seeded token. `--port` is Click's int conversion, so `0900` renders as `900` and a non-integer is a usage error (exit 2).",
        bio,
    ),
    implemented(
        "security-audit",
        "xpst-cli",
        "The six live checks (credential file modes, dashboard bind, MCP readonly, provider mode, ffmpeg, encrypted storage) with `indent=2` ASCII-escaped JSON; payload byte-compared with the Python CLI.",
        security_audit,
    ),
    implemented(
        "mcp list",
        "xpst-mcp",
        "The captured Python tool registry in Python's order, rendered with `json.dumps(indent=2)`; payload byte-compared with the Python CLI.",
        mcp_list,
    ),
    implemented(
        "mcp start",
        "xpst-mcp",
        "Serves the 47-tool surface over stdio in-process (`xpst_mcp::serve_stdio`, the same loop the `xpst-mcp` binary runs); a bare `xpst mcp` starts it too, as the shipped Click group does. 42 of the 47 tools are ported (`xpst_run`, `xpst_post`, `xpst_analytics`, `xpst_cross_post_analytics`, `xpst_followers`, `xpst_best_time`, `xpst_security_audit`, `xpst_suggest_caption`, `xpst_generate_ideas`, `xpst_transcript`, `xpst_search`, `xpst_activity`, `xpst_schedule_list`, `xpst_schedule_add`, `xpst_schedule_cancel`, `xpst_schedule_pause`, `xpst_schedule_resume`, `xpst_failures_retry`, `xpst_health`, `xpst_status`, `xpst_rate_limit_status`, `xpst_backfill`, `xpst_config_show`, `xpst_auth_status`, `xpst_byo_app`, `xpst_bio_get`, `xpst_capabilities`, `xpst_preflight`, `xpst_readiness`, `xpst_auth_start`, `xpst_providers`, `xpst_disconnect`, `messenger_set_rules`, `kb_query`, `kb_areas`, `xpst_setup_start`, `xpst_setup_status`, `xpst_setup_resume`, `xpst_setup_reset`, `xpst_stream`, `xpst_chat`, `xpst_publish_job`); the rest answer a typed `not_implemented`. Pinned by a protocol capture from the Python server (`tests/mcp_stdio.rs`, removed with the parity harness in M0.2) instead of a local-surface row, because the process never exits: initialize, tools/list, 171 byte-compared `tools/call` bodies across 18 scenarios (the schedule writers and the two config writers need `XPST_MCP_ALLOW_MUTATIONS=1`, so they live in their own; `xpst_analytics` needs its own seeded ledger and publish records; the `writers` scenario also byte-compared the `config.yaml` the calls leave behind). The three batch tools carried their own rows in the deleted capture: `batch_run_bluesky_only` (a Bluesky-only profile RUNS — the shipped `_handle_run` refuses only when NO uploader initialised — and the destination fails in the encoder, `Encoding failed: Unknown platform: bluesky`; the MCP twin `run_proceeds_on_a_profile_whose_only_destination_cannot_publish_video` still pins it), `batch_run_no_destinations` (nothing enabled: the shipped `_no_destinations_result`, `indent=2` with `isError: true` — no surviving test drives it), `batch_run_partial` (YouTube already posted, X failing: `partial_success: true`, the engine's own `any(is_published)` flag rather than the run's status word — no surviving test drives it) and `batch_run_video_and_text` (a video destination beside a text-only one: the run's destination set is the CONNECTED set, so Bluesky is an ATTEMPT that fails in the encoder — `Encoding failed: Unknown platform: bluesky` — and the run exits 1; the tool served the video route and dropped the row; the MCP twin `run_attempts_a_text_only_destination_beside_a_video_one` still pins it). The server also serves the consent/unknown-tool refusals. The server also ports **both** halves of `_argument_shape_block` (`guard::argument_shape_block`): a media path outside the config dir, the user's media folders, the system temp dir or `XPST_MEDIA_ROOTS` is refused before dispatch, and so is a URL-shaped argument (`url`, `webhook_url`, `callback_url`, `source_url`, `media_url`, `source`) that resolves to loopback, a private, link-local, reserved, multicast or metadata address or embeds credentials — with Python's sentence. The URL half is `xpst-surface::net_guard`, a port of `net_guard.validate_public_url` held to a 235-row capture (`crates/xpst-surface/tests/fixtures/python_net_guard.json`, removed with the parity harness in M0.2) that also pinned the blocklist tables and the exact sequence of hosts the guard resolves; the guard's own unit tests still cover both, `every_blocklist_table_row_is_refused` walks the tables themselves, and `the_refusal_branches_outside_the_tables_are_pinned` covers the branches no table reaches (CGNAT, the unspecified addresses, and the `fec0::/10` acceptance).",
        mcp_start,
    ),
    implemented(
        "app",
        "xpst-app",
        "Locates the installed desktop shell in the same preference order and prints the same not-found guidance (exit 1); byte-compared with the Python CLI.",
        app,
    ),
    implemented(
        "dashboard",
        "xpst-api",
        "Runs the `xpst-api` router on the bound socket: Python's two startup lines and blank line, the Rich INFO block (credential-store mode, token readiness, accepted-credential count, the non-loopback warning), uvicorn's lifecycle lines, and the exit codes a shell sees — 0 on SIGINT, 143 on SIGTERM, 3 when the port is taken, 1 for a port outside 0-65535 (`OverflowError`, after the banner printed the requested value). The SIGINT/SIGTERM handlers are installed before the socket starts listening, as uvicorn's `capture_signals` does before `Server.startup` binds, so a signal sent the instant the port accepts drains the server instead of killing it with the default disposition. `--port` honours its declared `envvar` (`XPST_DASHBOARD_PORT`: flag, then variable, then 8080; empty is unset; a non-integer is Click's exit-2 usage error), which the parity manifest now records. Startup text, the port the server answers on, the readiness line and the exit code are compared against the Python command by `crates/xpst-cli/tests/server_launch.rs`, a process harness that spawns both engines, waits for the port, sends the signal and compares — including a probe-less signal on accept. The live-auth cache warm-up is not ported (no live prober yet), which is the same divergence `xpst-api` records for `/api/providers`.",
        dashboard,
    ),
    implemented(
        "ui",
        "xpst-api",
        "The same server with `ui`'s startup text, the `No web UI build found` warning, the readiness line (text and `--json`: `url`, `pid`, `ui_built`) and `ui`'s exit codes (1 on SIGINT, 143 on SIGTERM). `_ui_dist_dir` is ported (`XPST_UI_DIST`, then the checkout's `ui/dist`); the browser launch is not, which the parity ledger recorded as a deviation (the ledger was removed with the harness in M0.2). Compared against the Python command by the same process harness.",
        ui,
    ),
    implemented(
        "best-time",
        "xpst-store",
        "Hour-of-week engagement buckets from `analytics.db` (`BestTimeAnalyzer.analyze`), ranked by Python's rounded average with the first snapshot per post and `collection_status: failed` rows excluded; payload byte-compared with the Python CLI on empty, seeded and platform-filtered ledgers.",
        best_time,
    ),
    implemented(
        "kb areas",
        "xpst-store",
        "Discovered knowledge areas in course order (`order_index`, label, id) with their nugget counts, read from the workspace's `areas.json`; payload byte-compared with the Python CLI. The reader reproduces `JsonKnowledgeStore._load_file`: a decode failure, an unknown key or a missing required key renames the file to `<name>.corrupt` and starts empty, while a non-object document escapes as Python's `AttributeError`. An invalid `--workspace` reproduces Python's uncaught `ValueError` contract — empty stdout, exit 1 — with the exception line on stderr instead of the traceback frames.",
        kb_areas,
    ),
    implemented(
        "schedule remove",
        "xpst-state",
        "Cancels one entry through the same local-store contract (`operation`/`scope`/`found`/`cancelled`/`entry`, `POST_NOT_FOUND` on an unknown id) with `--dry-run`; payload and resulting `schedule.json` byte-compared with the Python CLI. Control characters in a caption are escaped (`\\u0001`) in the written file, so both engines can read it back.",
        schedule_remove,
    ),
    implemented(
        "kb course",
        "xpst-store",
        "The assembled course outline (`assemble_course`): areas in course order, each with its nuggets in beginner->advanced order and a trailing `Unassigned` module for unclaimed nuggets; payload byte-compared with the Python CLI. The store reader is strict like `Nugget.from_dict`/`Area.from_dict`, so an unknown or missing key quarantines the file exactly as Python does.",
        kb_course,
    ),
    implemented(
        "kb doctor",
        "xpst-store",
        "The read-only health report (`doctor.diagnose`): dependency probe, store integrity, embedding widths, orphaned areas/nuggets, queue counts and the manifest source count, with the same severities, messages and exit code; payload byte-compared with the Python CLI. The optional-dependency probe asks an interpreter out-of-process (`XPST_PYTHON`, else `python3`), because a Rust binary has no `sys.path`.",
        kb_doctor,
    ),
    implemented(
        "kb migrate-store",
        "xpst-store",
        "The JSON-store probe and the honest LanceDB refusal (`{\"ok\": false, \"error\": \"lancedb is not installed\"}`, exit 1) plus the `no JSON store found` answer; payload byte-compared with the Python CLI. The vector store is not ported, so a machine with the knowledge extra would migrate in Python (named divergence).",
        kb_migrate_store,
    ),
    implemented(
        "kb query",
        "xpst-store",
        "Substring search over the JSON store (`query_nuggets`): `workspace`/`query`/`mode`/`count`/`nuggets` with citation, timestamps, a null score and the area id; payload byte-compared with the Python CLI. The embedding stack is not ported, so the semantic path is not taken — the same answer Python gives without the knowledge extra or on an unembedded store.",
        kb_query,
    ),
    implemented(
        "search",
        "xpst-store",
        "`kb query` on the `default` workspace rendered with `json.dumps(indent=2)` (ASCII-escaped), including Python's text-mode quirk of reading a `hits` key the payload never carries; payload byte-compared with the Python CLI.",
        search,
    ),
    implemented(
        "readiness",
        "xpst-cli",
        "The first-run report (`build_readiness_report`): the canonical provider status shared with `providers`, the ban-risk registry, the local folder set and the yt-dlp/FFmpeg helper probes, with `--fix` creating the same folders; payload byte-compared with the Python CLI (the `python` row reports the Rust engine, and `--fix` does not rewrite `config.yaml`).",
        readiness,
    ),
    implemented(
        "verify-media",
        "xpst-media",
        "The per-destination ingest verdict (`PostPreflightService.plan` with readiness off): `-p all` resolved through `enabled_destinations`, the `media_spec` check list and the raw ffprobe document in ffprobe's own key order, the `--plan` post plan and transform plans, and the exit-1-on-error contract; payload byte-compared with the Python CLI.",
        verify_media,
    ),
    implemented(
        "post",
        "xpst-publish",
        "The whole command. `--dry-run` is the resolved destination set (`resolve_targets`, never an implied 'all'), the one content verdict, the per-destination route plan with its envelope/constraints/blockers/warnings/visibility, the ingest plan, the visibility advisories and the posting-window deferral — composed by `xpst-publish` into the pipeline's `plan`/`confirm` (a frozen per-destination intent per destination, with the limits gate asked through its advisory path so nothing is claimed). Payload byte-compared with the Python CLI over a profile with no destinations, one destination with a real media file, and a destination whose preflight blocks. The posting window is read off the wall clock, so every row that can carry a `deferral` note pins the clock through `XPST_NOW_MS` (both engines honour it) and records the instant it was captured at: the note's presence, its `reason` and its sentence are part of the compared bytes, including the paused shape (`paused: true`, `deferred_would_apply: false`). The 8:00/23:00 half-open boundary is pinned by `crates/xpst-publish/src/window.rs`'s unit test rather than by a byte row, because a row can only pin one instant. A block the shipped engine can produce that this engine cannot is reported `unavailable: <code> on <platform> — <reason>` instead of being invented or dropped; the list is empty today because the loudness check (`xpst-media::loudness`) is ported. Without `--dry-run` the command publishes through the pipeline: the posting window is a side effect (outside 08:00-23:00 local the post is queued to the schedule store with `fire_at = resume + 1 minute`, or refused with nothing queued on a paused deployment), the limits gate CLAIMS a slot, the plan is journalled, and `state.json` is written through the real sink. Three adapters publish through the pipeline: Bluesky (`xpst-provider-bluesky` over the shared `xpst-provider` HTTP stack), YouTube (`xpst-provider-youtube`'s resumable `videos.insert` driver) and X (`xpst-provider-x`'s chunked media upload and `POST /2/tweets`). Each is proven against the scripted fake transport — a successful publish, a 429 (deferred, both cooldown ledgers written), a lost answer (unconfirmed, reconciled where the provider allows it and `Unknown` where it does not), a duplicate (skipped), a delete/readback round trip where the provider has one, and the window at 03:00 and 09:00 with an injected clock. The X adapter's provider call runs inside `spawn_blocking` (its transport is synchronous and the live client is `reqwest::blocking`, which panics on a runtime thread), and a test drives it from inside a `tokio` runtime. YouTube and X mint their ids server-side, so a lost answer is `Unconfirmed` (never `Failed`) and `reconcile` answers `Unknown` — the destination stays blocked rather than retried blind (design risk #6 / #10). The X media `APPEND` `204`-with-no-body shape is modelled by the fake and asserted by a test, and the shape registry is keyed on the path, not the full URL. A rate limit records the strike in `rate_cooldowns.json` (the Python schema) as well as `rate_limits.json`, so the two engines agree during the dual-run window. The live document itself was replayed from `crates/xpst-publish/tests/fixtures/python_post_live.json` (20 rows: 12 CLI, 8 MCP; removed with the parity harness in M0.2), captured from the shipped engine driving the real command and the real `xpst_post` handler against an `httpx.MockTransport` — a publish, a 429, a lost answer, a deferral, a paused deployment, a seeded cooldown, a requested-but-unconnected destination (inside and outside the window), a video to a text-only destination (inside and outside the window), a missing credential, and a per-destination caption override, on both surfaces. The two providers tranche 6 adds had their own capture (`crates/xpst-publish/tests/fixtures/python_post_live_providers.json`, 14 rows: 10 CLI, 4 MCP; removed with the parity harness in M0.2) from `xtask/scripts/capture_post_live_providers.py`, which drove the same two surfaces against fakes of the YouTube Data API and the X API; `crates/xpst-publish/tests/provider_fixture.rs` replayed it field by field (both removed with the parity harness in M0.2) — every top-level field, every `destinations[]` key, every `platforms.<p>`/`results.<p>` key (including the keys the shipped entry does NOT carry: `retryable`/`terminal` are emitted only when the uploader declared a class) and the MCP `metadata` object key by key — and names the three recorded divergences (a lost answer is `pending`/`unconfirmed` here and `failed`/`UNVERIFIED` there, a duplicate is `skipped_duplicate` here and a `failed` row there, and a provider 429 is a deferral here and a `failed` row there). The MCP `metadata` is no longer a divergence: each adapter records what its uploader reported (`{caption_sent, quality, tags, title, video_mode}` for YouTube, `{auth_mode, content_type, text_length}` for X, `{cid, content_type, handle, images, rkey}` for Bluesky) and the document serves it verbatim, with only the preflight's scratch `path` and the ffprobe binary's own error text masked. The window's precondition is the plan's own `posting_destinations`: a post nothing could publish is refused or skipped, never queued. A missing credential is the uploader's own failure for **that** destination — `BLUESKY_NOT_CONFIGURED`, `YOUTUBE_UPLOAD_ERROR: YouTube credentials expired or missing. …`, `X_API_V2_NOT_CONFIGURED: …` — settled per destination by the pipeline, so one destination's missing credential never fails another's post (the shipped engine builds one uploader per platform); the run reports one failed row per affected destination and exits the auth family. The live factory is one function both surfaces call (`xpst_publish::live::build_live_adapter`), and YouTube's stored token is refreshed by `yup-oauth2`'s authorized-user authenticator when the access token has expired, exactly as the shipped `_get_service_direct` refreshes it — a fixed bearer would work only for an hour and then report `YOUTUBE_AUTH_EXPIRED` where Python publishes. A supplied `Reconciler` settles a YouTube destination (`Found`/`Absent`/`Unknown`), so the read-back seam the design reserves is reachable; with none, the honest `Unknown` keeps the destination blocked. A limits refusal is reported `deferred` with its resume instant — the cooldown ledger's own `until_iso`, naive and second-precision, and the MCP document serves the shipped cooldown branch's own metadata (`{deferred, cooldown, dry_run, resume_after, remaining_s}`) verbatim — and an unconfirmed attempt is `pending` with a non-zero exit. A provider 429 is the uploader's own failure in the shipped document (`BLUESKY_RATE_LIMITED`, `retryable: true`, exit 4) — the text path has no cooldown gate to turn it into a wait — so the two 429 rows are byte-compared too; the three rows whose outcome is a recorded divergence are pinned Rust-side by `crates/xpst-publish/tests/live_branches.rs`, which also covers a rejected app password, a session that expired mid-post (`BLUESKY_POST_FAILED: HTTP 401`, not `BLUESKY_AUTH_FAILED`), a session that expired at the login (`BLUESKY_POST_FAILED: BLUESKY_SESSION_ERROR: …`, the shipped `_create_session` sentence wrapped by `post_text`), a 5xx (unconfirmed, never retried), a limits refusal's own document, a pacing deferral's own document, a duplicate across processes (the content-derived key rewrites one record instead of appending a second), a quota failure's shipped `describe_remediation` hint and the `NothingToPublish` document — on both surfaces. Text mode renders plain lines instead of Rich's output (`--json` is the parity surface). Divergences: a published Bluesky post reports its AT-URI as `post_id` where Python reports `null` (its normalizer drops an id containing `://` and keeps only the permalink); the record key is derived from content where Python lets the PDS generate one, so re-posting identical text is one record rather than two (design risk #10); a text post consults the cooldown ledger, which Python's text path does not; and a lost answer on a text post is reconciled by the content-derived key and reported `published` where Python's text path has no read-back and reports `UNVERIFIED` (the same PDS behaviour, a different recovery).",
        post,
    ),
    implemented(
        "run",
        "xpst-source",
        "The whole command: the destination set (`_refuse_unless_routed` — the format route ∩ connected accounts, refused with the canonical `NO_CONNECTED_ACCOUNTS` error and exit 2 before the source is asked; the set the run then PUBLISHES to is the CONNECTED set, because the shipped `check_and_post` iterates `engine._platforms` — every initialised uploader — and `_process_video` has no `_content_refusal`, so a text-only destination beside a video one is an ATTEMPT that fails in the encoder with `Encoding failed: Unknown platform: <p>`; `run_attempts_a_text_only_destination_beside_a_video_one` (MCP, still live) pins it, and the deleted row `run_partial_success_when_a_text_only_destination_is_missing` pinned the severity case — a video live on YouTube and still missing on Bluesky is `partial_success: true`/exit 1, not `no_new_videos`/exit 0), the pidfile guard (`xpst.pid`, the same `flock` the shipped `PidfileLock` takes, so a `run` cannot overlap a `watch` or a `serve` loop), the source fetch (`xpst-source`: a yt-dlp child process for TikTok/YouTube/X, a directory scan for local, `health.sources.<name>` recorded on failure), `filter_new` (a video is new when at least one destination has not posted it — asked under the RAW source id, the key the shipped engine writes) and, per new video, the download (`SourceService::download`, because a yt-dlp listing carries no media path) followed by one `publish_live_with` recorded under that same source id, and the cycle stamp the shipped `check_and_post` writes at the END of the branch that processed a candidate (`health.last_check`, which `xpst status` renders — a cycle that fetched and failed every upload still records that it ran, while a cycle that fetched nothing or found everything already posted returns early and leaves the stamp alone; pinned by `crates/xpst-cli/tests/run_cycle_stamp.rs`, because a wall-clock stamp cannot go in a byte fixture). A download that fails is a per-candidate failure (the batch rule reads it as \"no destination was attempted\", exit 10). A source that cannot fetch is a per-candidate failure — the run reports `source_failed` and exits 1 instead of the shipped `no_new_videos`/exit 0 — and a source that is merely unconfigured is reported as such. `--dry-run` serves the shipped `{dry_run, network, videos}` document, whose `targets` is `list(engine._platforms.keys())` — the CONNECTED set, not the video route (the deleted row `run_dry_run_serves_the_connected_set`); the live run serves `{status, network, results}` with the batch verdict's exit code. `--bidirectional` (and `--source all`) is a DIFFERENT cycle, ported as `xpst_publish::bidirectional` (`check_and_post_bidirectional`): the posting window is a precondition of the whole cycle (outside 08:00-23:00 local nothing is fetched and the run reports `no_new_videos`/exit 0), the record key is the composite `source:video_id`, a post goes to the OTHER platforms only, and a caption already live elsewhere is deduped by its caption hash; the 24-hour `MAX_CROSS_POST_AGE_HOURS` window drops an old item. Its `--dry-run` serves the shipped `{dry_run, network, posts}` document. Payload byte-compared with the Python CLI over a profile with no destination (JSON and text), a run whose only source is unconfigured (`no_new_videos`, exit 0), the same cycle under `--dry-run`, a live pidfile holder (the refusal, its Rich wrapping and exit 1), a scripted `yt-dlp` source that lists one entry and writes the file on download (the uploader's own sentence, and `downloads/111.mp4` asserted present), the same run in text mode, a `state.json` keyed by the raw id (the dry run selects nothing), and a source that cannot be fetched (a recorded divergence: the shipped engine swallows it into `no_new_videos` exit 0). The source half is proven separately against a scripted `yt-dlp` (`crates/xpst-source/tests/scripted_source.rs`): a listing, a source that cannot fetch (a per-candidate failure, never a silent empty list), a non-zero exit that still printed entries, and a download. **The live path is off by default**: a bare `run` refuses with `LIVE_PUBLISH_DISABLED` (a sentence naming `XPST_ALLOW_LIVE_PUBLISH=1` and `--dry-run`) and writes nothing — no fetch, no pidfile, no journal — because a bare `xpst run` posted to a real channel during this tranche's review. `--dry-run` needs no switch. The refusal sits after the destination refusal (a run with nothing connected is a diagnosis, not a publish) and is pinned by `crates/xpst-cli/tests/live_guard.rs` (the real binary, eight cases, red-then-green) plus two divergence rows. **The anti-bot gate is the BATCH one, not the manual one**: the shipped `check_and_post` → `_process_video` reaches `upload_to_platform` with `ignore_window=False`, so outside 08:00-23:00 local every destination that still needs an uploader fails with `Outside posting hours (8am-11pm), deferred` and NOTHING is queued — the deleted row `run_outside_the_window_fails_the_gate` pinned the payload and asserted `schedule.json` is absent; no surviving test drives `run` outside the window. The gate is asked PER CANDIDATE with the destinations that are still missing, because the shipped `_process_video` settles `state.is_video_posted` per destination BEFORE it builds an uploader (`engine.py:726`): an already-live destination is an `already_posted` no-op (`published`) and never reaches the gate, and a requested-but-unconnected destination is `skipped_unconnected_result` (R3) — the deleted row `run_outside_the_window_settles_an_already_posted_destination` pinned both halves outside the window (the inside-the-window row `run_already_posted_destination_is_a_noop` could not see it, because there both engines agree); no surviving test drives it. A destination `_content_refusal` settles first (`engine.py:143`) is refused with its own `UNSUPPORTED_FORMAT` sentence and never reaches the gate either, so the batch exits 10 rather than reading the gate's `metadata.deferred` as a non-attempt — pinned by the deleted row `backfill_outside_the_window_refuses_an_unsupported_destination` (a video to a Bluesky-only profile); no surviving test drives it. **`run` has no content refusal**: `check_and_post` → `_process_video` goes straight to `upload_to_platform`, which asks the gate FIRST and only then encodes, so OUTSIDE the window a text-only destination gets the gate's deferral (the ledger's `run_outside_the_window_defers_a_text_only_destination` claim — never a captured row, so nothing replayed it, and no surviving test drives it) and INSIDE it the encoder's own sentence. A Bluesky-ONLY profile is still refused before the source is asked, because the video route resolves to nothing — the resolver's own `NO_ROUTE_FOR_FORMAT` and exit 2. The MCP `xpst_run` is the shipped handler's rule instead — it refuses only when NO uploader initialised — so a Bluesky-only profile RUNS, and because `check_and_post` → `_process_video` has no content refusal the destination fails in the ENCODER (`Encoding failed: Unknown platform: bluesky`), which is the shipped sentence for that path (the deleted row `batch_run_bluesky_only`; the MCP twin `run_proceeds_on_a_profile_whose_only_destination_cannot_publish_video` still pins it). The gate's `metadata.resume_after` is the shipped `AntiBotProtection.next_posting_time().isoformat()` — a LOCAL datetime, so the sentence carries the machine's own offset (`2026-12-09T08:00:00-07:00`); the Rust engine rendered it in UTC, which no row could see because every batch row ran under the pinned `TZ=UTC` where the two renderings coincide — the deleted row `run_outside_the_window_names_the_local_resume` pinned a real zone and the deleted MCP row `batch_run_outside_the_window` pinned the same instant on the wire; no surviving test pins the local offset. The Rust engine used to DEFER (queue a schedule entry, the manual surfaces' behaviour), report `video_id: null` with no destination rows, and exit 10. Divergences: no Rust encoder exists, so a video is published from the file the source produced; the network probe is reported but never blocks (the shipped engine only warns); the Rust CLI has no `setup_logging` subsystem, so the RichHandler block the shipped engine writes to stderr is absent (the `pidfile_held` row names it and compares stdout exactly); text mode renders plain lines instead of Rich's output; the live-publish guard itself is a divergence (the shipped engine has no switch).",
        run,
    ),
    implemented(
        "watch",
        "xpst-source",
        "The loop and the interval policy: `--interval` else `schedule.check_interval` (900 s), the bidirectional sleep jittered by `AntiBot.get_jittered_interval` (`base + base * uniform(-0.3, 0.3)`, floored at 60 s — pinned by a unit test against the shipped formula), the catch-up tick (`Scheduler._needs_catch_up`: `last_wake_check` older than `check_interval * 2` — never `schedule.catchup_window` — prints the shipped `Mac was asleep. Running catch-up...` line and fetches 20 instead of 5; pinned by a unit test against the shipped threshold), the same pidfile guard `run` takes held for the whole loop, and the same source fetch and publish path — each new video is downloaded and published through the composition root `run` uses (`xpst_publish::candidates::publish_candidate`), not merely fetched — and each cycle stamps `health.last_check` before `last_wake_check`, the order the shipped `Scheduler._run_check` writes them in (a watch tick stamps `last_check` unconditionally, because `_run_check` does — unlike `run`, whose engine returns early on an empty cycle). The bidirectional branch is the shipped one too: it calls `check_and_post_bidirectional` (posting window first, composite `source:video_id` keys, cross-post to the other platforms) rather than fetching every source into the run's targets. A watch with no destination is refused at startup with the canonical error instead of looping on an empty run. The shipped `watch` has no `--json`, so the parity surface is the startup refusal (byte-compared with the Python CLI in text mode, including the banner that precedes the pidfile guard) and the interval policy (pinned by a unit test against the shipped formula, because a row can only pin one draw). The loop itself is not byte-compared: it never exits. **The live path is off by default** (a bare `watch` refuses with `LIVE_PUBLISH_DISABLED` before the banner, the pidfile and the loop; `watch` has no `--dry-run` in either engine, so `XPST_ALLOW_LIVE_PUBLISH=1` is the only way in), and each cycle prunes the plan journal's finished records older than a day so a long-running loop does not grow `plans/` without limit (`crates/xpst-pipeline/tests/prune.rs`). Each cycle asks the anti-bot gate the BATCH way, PER CANDIDATE and with the destinations that are still missing (`batch_window_refusal_with`): the shipped `_process_video` settles `state.is_video_posted` before it builds an uploader (`engine.py:726`), so an already-live destination is an `already_posted` no-op (`published`) and never reaches the gate — the deleted row `watch_outside_the_window_settles_an_already_posted_destination` pinned it (the Rust loop passed an EMPTY already-posted set and stamped the gate's deferral onto a live post); no surviving test drives `watch` outside the window. The destination set is the CONNECTED set, as in `run`, and a text-only destination is the encoder's own `Encoding failed: Unknown platform: <p>` row inside the window. Divergences: text mode renders plain lines instead of Rich's output, the Rust CLI has no `setup_logging` subsystem, so the RichHandler block is absent (the `pidfile_held` row names it), the shipped `watch` runs `_check_crash_recovery` before its first cycle and prompts `Retry incomplete uploads?` (the Rust loop has no crash-recovery subsystem; the prompt is stripped by the text row's table stripper), and the live-publish guard is a divergence (the shipped engine has no switch).",
        watch,
    ),
    implemented(
        "schedule run",
        "xpst-state",
        "The fire path: the pause marker first (an unreadable marker fails CLOSED; a paused queue reports `paused` and exits 1), then `get_due()` (`status == \"pending\"` and `scheduled_time <= now`, compared as INSTANTS — a legacy naive stamp is local wall clock; the selection is in STORE order, never sorted by `scheduled_time`, and `due_at == now` IS due because the shipped comparison is `instant <= cutoff`; a paused QUEUE is a marker, not an entry status, so `get_due` still lists it and `claim_due` is the gate that takes nothing), then `claim_due()` (pending → processing under the cross-process lock, so cron and a daemon cannot both post it; an empty claim reports `nothing_due` with the `claimed by another worker` note), then one `publish_live_with` per entry routed by `entry_fire_route` (a stored `content_type` wins; a legacy entry is classified by its file, and a placeholder `.txt` fires as TEXT), then `mark_complete` (a success stamps `completed_at` and appends the next occurrence of a recurring entry; a failure stamps `failed`). An all-deferred entry is REQUEUED with the window's own resume instant, never marked failed (G11) — the shipped `cli.py:6839` branch asks `metadata.deferred` on every row, and the anti-bot gate's row (`success=False`, `outcome=\"failed\"`, `metadata.deferred`) is exactly that, so the deleted row `schedule_run_outside_the_window_requeues` pinned the requeue (the entry back to `pending` with `scheduled_time` at the window opening and `error: \"deferred: outside posting window\"`); `crates/xpst-cli/tests/schedule_fire.rs::an_all_deferred_entry_is_requeued_not_failed` still pins the requeue at the fire-loop level. The Rust engine asked the outcome WORD, so the gate's row was marked `failed` and the entry was lost. `--dry-run` serves the shipped `{status: dry_run, count, posts}` document. Payload byte-compared with the Python CLI over a paused queue, an empty queue, and a selection row that pins `get_due()`'s ORDER: a future entry, a completed one, an unparseable stamp and two due entries whose store order is the reverse of their scheduled order — the two due ones come back in STORE order, not sorted. The claim/requeue/mark-complete transitions are pinned Rust-side (`crates/xpst-state/src/fire.rs`): `claim_due` returns the entries it just moved to `processing` (a re-filter of `pending` after the write answered empty and stranded every claimed entry in `processing` forever), stamps `claimed_at` from the CLAIM instant, and three tests drive claim → `mark_complete` and claim → `requeue` against the store. A byte row can only observe the dry-run selection. The TEXT route is its own document: a due `content_type: \"text\"` entry fires through `engine.post_text` → `upload_text_to_platform` → `uploader.post_text`, so a missing X cookie jar reports `X_POST_TEXT_ERROR: X cookies not found. Run: xpst auth x` (the media path's `_upload_twikit` reports `X_UPLOAD_ERROR: …` for the same fact), and `upload_text_to_platform` records NOTHING on failure while `CrossPostEngine.post_text` still ends with `self.state.save()` — so `state.json` is materialised with the facts it already had and carries no dead-letter record. Both halves were byte-compared by the deleted row `schedule_run_text_entry_reports_the_text_sentence` (schedule.json AND state.json), and the GATE path's `state.json` was pinned by the deleted row `schedule_run_outside_the_window_requeues` (`files_absent_after`: the shipped engine materialises the document even though the gate refused every destination, so the Rust engine must write one too — it wrote none). A destination `_content_refusal` settles BEFORE `upload_to_platform` (`engine.py:143`) is a real ATTEMPT that failed: the shipped `post_exit_code` counts it (its `attempted()` drops only `already_posted`/`deferred`/`skipped_unconnected`), its `UNSUPPORTED_FORMAT` sentence maps to `EXIT_PLATFORM_UNAVAILABLE`, and the entry is marked `failed` with the batch exiting 10 — the deleted row `schedule_run_content_refused_destination_fails_the_entry` pinned the payload, the exit code and the `failed` entry on a Bluesky-only profile (the Rust engine read the row as a non-attempt, returned 0 and marked the entry `completed`); no surviving test drives it. The refusal is asked with the ENTRY's own route — `post_text` asks `_content_refusal(platform, \"text\")` and `post_manual_image` asks `\"image\"` — so a text entry to a video-only destination is a `UNSUPPORTED_FORMAT` row naming the TEXT format and the entry fails with exit 10 (the deleted row `schedule_run_text_entry_to_a_video_only_destination`), and the same for an image entry (the deleted row `schedule_run_image_entry_to_a_video_only_destination`); the Rust engine asked about video for every route, found nothing to refuse, and reported no row at all (the entry was `failed` with an empty `error` and `post_results: {}`, exit 1). A requested-but-UNCONNECTED destination is `skipped_unconnected_result` in the shipped `post_manual` and never reaches the gate, so the entry is a FAILED fire (`all_success` is `all(is_published)` over every row, the skip included) while the batch still exits 0 — the deleted row `schedule_run_unconnected_destination_is_a_failed_fire` pinned it outside the window, where the Rust engine passed the REQUESTED set as the connected set, stamped the gate's deferral on the entry and REQUEUED it (`pending`, `scheduled_time` moved to the window opening) instead of marking it failed. One recorded divergence: `mark_complete` stamps `completed_at` from the COMPARISON clock (`xpst_publish::now(&env)`) where the shipped `ScheduleManager.mark_complete` stamps `datetime.now().isoformat()`; under `XPST_NOW_MS` the two differ (`2026-12-04T16:00:00.000000` vs the wall clock), in production they agree, and the deleted fixture masked `completed_at` so no row could tell. **The live path is off by default**: a bare `schedule run` refuses with `LIVE_PUBLISH_DISABLED` after the pause marker and before `get_due()`, so a refused tick claims nothing and leaves the queue untouched (`crates/xpst-cli/tests/live_guard.rs`); `--dry-run` needs no switch.",
        schedule_run,
    ),
    implemented(
        "backfill",
        "xpst-source",
        "Candidate selection over `posted_videos` (`engine.backfill`): a destination is missing when its key is absent from `posted_to` (an EMPTY object is not missing — the shipped engine creates the record for a failed attempt too), the file is `<download_dir>/<video_id>.mp4` and a record whose file is gone is skipped with the shipped warning, and `--limit` applies BEFORE the filter (`cli.py:1938` slices `list(posted_videos.items())[:limit]` first, so a fully posted record still consumes the budget). `--dry-run` serves the shipped `{dry_run, candidates: [{video_id, missing_platforms}]}` document; the live run publishes each candidate through the composition root to exactly its missing destinations and reports the batch verdict (`batch_outcome`: `published`/`partial`/`failed`/`nothing_to_do`/`skipped`, the shared exit family, `failed_destinations`). Payload byte-compared with the Python CLI over a profile with a partially posted record, a fully posted record, a `--limit` whose first record is fully posted (so `--limit 1` selects nothing and `--limit 2` reaches the second), and an empty state. The live publish path is the composition root, and it keys the record on the FILE (`<stem>-<content_hash[:8]>`, `post_manual`'s rule) so the original record's `posted_to` is untouched and a new record appears — the shipped engine's own state document for the same act. The MCP `xpst_backfill` additionally filters candidates by its `source` argument BEFORE the limit (`engine.py:1354-1363`), which the CLI has no option for. **The live path is off by default**: a bare `backfill` refuses with `LIVE_PUBLISH_DISABLED` before it reads the state, so a refused backfill writes nothing (`crates/xpst-cli/tests/live_guard.rs`); `--dry-run` needs no switch. **The anti-bot gate is the batch one**: `engine.backfill` → `post_manual` reaches `upload_to_platform` with `ignore_window=False`, so outside the window the candidate FAILS with `Outside posting hours (8am-11pm), deferred` (the file-derived id and the record's caption still name it) and nothing is queued — the deleted row `backfill_outside_the_window_fails_the_gate` pinned the payload and asserted `schedule.json` is absent; the MCP twin `backfill_asks_the_gate_with_each_candidates_own_missing_set` still drives the outside-window document, but only on the MCP side. The gate is asked PER CANDIDATE with that candidate's own `missing` set (`engine.py:1370-1371`), so a record already posted to one requested destination is not stamped with a gate failure for it — the deleted row `backfill_outside_the_window_asks_each_candidates_own_missing_set` pinned a half-posted record outside the window (YouTube `published`, only X carrying the gate's sentence); the MCP twin of the same name still pins the per-candidate missing set. A requested-but-unconnected destination is a ROW, not a silent drop (R3): the shipped `post_manual` records a row per requested platform and asks whether an uploader exists (`engine.py:832-836`), so `backfill --platforms youtube,threads` reports `SKIPPED_UNCONNECTED: …` for threads and exits 0 — the deleted row `backfill_reports_a_requested_but_unconnected_destination` pinned it; no surviving test drives it.",
        backfill,
    ),
    implemented(
        "failures retry",
        "xpst-source",
        "Target resolution and the re-publish (`recovery_service.plan_failure_retry` / `execute_failure_retry`, the same service the MCP tool calls): the plan is side-effect free and answers the exact verdict the executing path acts on, so a retry that will be refused never constructs an engine. Four distinct refusals — `VIDEO_NOT_FOUND`, `NO_RECORDED_FAILURE`, `NO_LOCAL_FILE` (the shipped `sorted(download_dir.glob(f\"*{video_id.split(':')[-1]}*\"))` filtered to the four video suffixes) and `RETRY_FAILED` — and `posted` is true only when the destination accepted the post (`attempted` records that a call was made, `scope: platform_upload` says where the effect lands). A successful retry clears the record's dead-letter entry. Payload byte-compared with the Python CLI over an unknown id, a record with no failure on that platform, a record with no local file (a `.txt` beside the id is not a candidate), and an attempted retry whose destination has no credential — `attempted: true`, `posted: false`, the uploader's own sentence — in JSON and in text. The YouTube credential sentence is the three-way one the shipped `SessionManager.get_youtube_service` produces (`not configured yet` / `expired or invalid` / the `_get_service_direct` fallback), decided from the stored token document rather than hardcoded. **The live path is off by default**: a bare `failures retry` refuses with `LIVE_PUBLISH_DISABLED` before the target is resolved, so a refused retry reads nothing and writes nothing (`crates/xpst-cli/tests/live_guard.rs`). **The anti-bot gate is the batch one**: `execute_failure_retry` → `post_manual` reaches `upload_to_platform` with `ignore_window=False`, so outside the window the retry reports `attempted: true`, `posted: false`, `RETRY_FAILED` and the gate's own sentence, and nothing is queued — the deleted row `failures_retry_outside_the_window_fails_the_gate` pinned it and asserted `schedule.json` is absent; no surviving test drives the outside-window retry document. The Rust engine used to defer and then report `retry failed` with no sentence at all.",
        failures_retry,
    ),
    implemented(
        "preflight",
        "xpst-core",
        "The config-aware route plan (`build_route_plan`): target resolution from the config's enabled flags, the per-destination state/reason/envelope/constraints/blockers/warnings/transform/visibility payload, the ban-risk advisory and the read-only quota gate; payload byte-compared with the Python CLI. `verify_media`'s loudness check is ported but the route plan pins `check_loudness=False`, so `preflight` never spawns the extra ffmpeg pass.",
        preflight,
    ),
    implemented(
        "analytics export",
        "xpst-store",
        "The local export: post-id discovery from `state.json` (canonical `id`, legacy `post_id`, unknown platforms appended in state order), the `--platforms` filter, the totals and per-platform totals, the `collection_status` block, the `json.dump(indent=2, ensure_ascii=False)` document and the CSV BOM + `\\r\\n` header; payload and written file byte-compared with the Python CLI (`exported_at` masked). The per-platform metric collectors are not ported, so the export carries the answer a credential-less profile gets (empty metrics, `collection_status.status: ok`).",
        analytics_export,
    ),
    implemented(
        "plugins list",
        "xpst-cli",
        "The installed-plugin inventory: `~/.xpst/plugins` resolved from HOME (not `XPST_CONFIG_DIR`, as `DEFAULT_PLUGIN_DIR` does), the directory created on a fresh profile, and the `{plugins, count}` payload with `list_plugins()`'s five keys in order; payload byte-compared with the Python CLI. A plugin is Python code, so the inventory is asked of an interpreter (`XPST_PYTHON`, else `python3`, else `python`) running the shipped `PluginManager` — the same out-of-process shape `kb doctor` uses.",
        plugins_list,
    ),
    implemented(
        "plugins docs",
        "xpst-cli",
        "The generated markdown: the header, the `Auto-generated on` stamp, the plugin count, and per plugin its name, version, description, capabilities and `config_options` rows, written to `--output` or carried in the payload; payload and written file byte-compared with the Python CLI (the stamp masked). Same interpreter delegation as `plugins list`.",
        plugins_docs,
    ),
    implemented(
        "schedule install",
        "xpst-state",
        "The Linux scheduler entry: `crontab -l` read, the prior xPST marker/command pair filtered out (including Python's `skip_next` quirk), the `*/N * * * * <bin> serve >> <log> 2>&1` line appended and written back with `crontab -`, plus `--remove`'s `crontab -`/`crontab -r` split and the `No crontab entries found` answer; payload and the resulting crontab byte-compared with the Python CLI against a stand-in `crontab` on PATH. The macOS LaunchAgent and Windows scheduled-task branches are not ported (named divergence).",
        schedule_install,
    ),
    implemented(
        "disconnect",
        "xpst-auth",
        "`disconnect_platform()` (the encrypted store's keys, the library-native plaintext files, `sessions/*<platform>*`, then `enabled: false` and the config save) behind the CLI's own destructive-action guard: a non-interactive or `--json` call without `--yes` answers `CONFIRMATION_REQUIRED` and exits 1 before anything is touched. Payload and the resulting `config.yaml` byte-compared with the Python CLI; the human view is plain text (standing divergence).",
        disconnect,
    ),
    implemented(
        "suggest-caption",
        "xpst-core",
        "The caption generator seeded from the video's filename stem (`Path(video_path).stem.replace(\"_\", \" \").replace(\"-\", \" \")`, captured as a grid of 43 rows from the shipped interpreter and replayed for both path flavours), the `{video_path, platform, char_limit, suggestions}` payload and Click's `exists=True` usage error; payload byte-compared with the Python CLI. The KB transcriber is not ported — the Rust engine always takes the stem fallback, which is Python's answer on a machine without the `knowledge` extra (named divergence, and the deleted fixture pinned the fallback branch by making the transcriber unavailable to Python too). The LLM path is the same divergence `generate caption` carries.",
        suggest_caption,
    ),
    implemented(
        "transcript",
        "xpst-store",
        "The three lookups in `Workspace.get_transcript()` order (`<id>.json`, `content:<id>.json`, then the first `transcripts/` file whose name contains the id) with `create=False`; a hit is `json.dumps(indent=2)` and a miss is the compact `{\"error\", \"video_id\"}` document with exit 1. Payload and exit code byte-compared with the Python CLI.",
        transcript,
    ),
    implemented(
        "wizard",
        "xpst-auth",
        "The deprecated alias of `setup`: the same resumable transaction (`start`/`status`/`resume`/`reset` with `alias: wizard`), the agent-mode envelope (`mode`, `interactive`, `all_pass`, `completed`, `next_action`), the `INTERACTIVE_REQUIRED` document with exit 3, the legacy checklist built from a captured `PLATFORM_GUIDES` table, and `--export-md`'s markdown (byte-compared with the shipped `export_markdown()`). Payload byte-compared with the Python CLI (transaction id and timestamps masked). The interactive executor (`run_wizard`, browser + live checks) is not ported — named divergence.",
        wizard,
    ),
    implemented(
        "setup",
        "xpst-auth",
        "The canonical setup transaction: `start`/`status`/`resume`/`reset`/`--finish-later` over `xpst_surface::setup_transaction` (the service the four `xpst_setup_*` MCP tools serve), the `alias: setup` envelope, and the `INTERACTIVE_REQUIRED` document with exit 2. Payload byte-compared with the Python CLI (transaction id and timestamps masked). The interactive executor (`run_setup`, which pip-installs yt-dlp and runs the live connectivity probes) is not ported — named divergence.",
        setup,
    ),
    implemented(
        "connect",
        "xpst-auth",
        "The two local halves: `--guide` renders the captured `PLATFORM_GUIDES` table (the same `resources/wizard_guides.json` the `wizard` port uses, including YouTube's richer payload) and `--dry-run` builds the plan document from it; a non-TTY invocation without `--test` answers the shipped `INTERACTIVE_REQUIRED` refusal with exit 3. Payloads byte-compared with the Python CLI. `--test` (`test_connections`) and the interactive `run_connect` flow are not ported — named divergence.",
        connect,
    ),
    implemented(
        "update",
        "xpst-cli",
        "`--components` without `--check`: `check_update_components(include_network=False)` — the app row, the helper rows (yt-dlp's version from the binary xPST would invoke, FFmpeg's from `-version`), and the bundled provider-metadata row, in the shipped key order. Payload byte-compared with the Python CLI (the engine's own version string and the `packages` section masked: those describe the installation, not the engine). `--check`, `--self` and the default path reach PyPI and stay stubs — named divergence.",
        update,
    ),
    implemented(
        "followers",
        "xpst-provider",
        "The stored-snapshot report: `latest_followers()` and `follower_history(limit=7)` from `analytics.db`, the sorted platform list, `count`/`growth`/`history` rows and the `total_followers` sum, rendered as `json.dumps(indent=2)`. Payload byte-compared with the Python CLI. The live `get_followers()` fetch is not ported (Python swallows every failure and falls back to the same stored numbers) — named divergence.",
        followers,
    ),
    implemented(
        "media fetch",
        "xpst-media",
        "The resolve-and-report half of `ensure_media_binaries`: a binary that already resolves is reported with its `source` and never downloaded, `--binary` selects and orders the rows, and a missing binary answers Python's own `missing (fetch disabled)` error with exit 1. Payload byte-compared with the Python CLI (the missing branch pinned with `XPST_MEDIA_AUTO_FETCH=0`). The download path (`fetch_media_binary` → `urlopen`) is not ported — named divergence.",
        media_fetch,
    ),
];

const fn implemented(
    path: &'static str,
    owner: &'static str,
    note: &'static str,
    handler: Handler,
) -> ImplementedCommand {
    ImplementedCommand {
        path,
        owner,
        note,
        handler,
    }
}

/// Look a command up by its space-joined path.
pub fn lookup(key: &str) -> Option<&'static ImplementedCommand> {
    IMPLEMENTED.iter().find(|command| command.path == key)
}

// Thin shims: `dispatch` only has `&mut dyn Write` handles, and the older
// handlers are generic over `W: Write`. `&mut dyn Write` implements `Write`, so
// the shim costs one reborrow and no allocation.

fn config_show(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut out_ref: &mut dyn Write = out;
    let mut err_ref: &mut dyn Write = err;
    commands::config::show(global, leaf, &mut out_ref, &mut err_ref)
}

fn config_validate(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut out_ref: &mut dyn Write = out;
    let mut err_ref: &mut dyn Write = err;
    commands::config::validate(global, leaf, &mut out_ref, &mut err_ref)
}

fn media_status(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::media::status(global, leaf, out, err)
}

fn verify_media(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::media::verify_media(global, leaf, out, err)
}

fn messenger_status(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::messenger::status(global, leaf, out, err)
}

fn providers(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::providers::run(global, leaf, out, err)
}

fn byo_clear(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::byo::clear(global, leaf, out, err)
}

fn byo_status(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::byo::status(global, leaf, out, err)
}

fn capabilities(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::capabilities::run(global, leaf, out, err)
}

fn chat_platforms(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::chat::platforms(global, leaf, out, err)
}

fn config_export(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::config::export(global, leaf, out, err)
}

fn config_fix(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::config::fix(global, leaf, out, err)
}

fn config_import(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::config::import(global, leaf, out, err)
}

fn config_set(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::config::set(global, leaf, out, err)
}

fn doctor(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut out_ref: &mut dyn Write = out;
    let mut err_ref: &mut dyn Write = err;
    commands::doctor::run(global, leaf, &mut out_ref, &mut err_ref)
}

fn refresh_tokens(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut out_ref: &mut dyn Write = out;
    let mut err_ref: &mut dyn Write = err;
    commands::refresh_tokens::run(global, leaf, &mut out_ref, &mut err_ref)
}

fn auth_status(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut out_ref: &mut dyn Write = out;
    let mut err_ref: &mut dyn Write = err;
    commands::auth_status::run(global, leaf, &mut out_ref, &mut err_ref)
}

fn health(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut out_ref: &mut dyn Write = out;
    let mut err_ref: &mut dyn Write = err;
    commands::health::run(global, leaf, &mut out_ref, &mut err_ref)
}

fn version(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut out_ref: &mut dyn Write = out;
    let mut err_ref: &mut dyn Write = err;
    commands::version::run(global, leaf, &mut out_ref, &mut err_ref)
}

fn status(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::status::run(global, leaf, out, err)
}

fn schedule_add(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::schedule::add(global, leaf, out, err)
}

fn schedule_list(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::schedule::run(global, leaf, out, err)
}

fn schedule_pause(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::schedule::pause(global, leaf, out, err)
}

fn schedule_resume(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::schedule::resume(global, leaf, out, err)
}

fn failures_list(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::failures::run(global, leaf, out, err)
}

fn failures_clear(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::failures::clear(global, leaf, out, err)
}

fn state_export(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::state::export(global, leaf, out, err)
}

fn state_import(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::state::import(global, leaf, out, err)
}

fn state_backup(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::state::backup(global, leaf, out, err)
}

fn quota(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::quota::run(global, leaf, out, err)
}

fn logs(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::logs::run(global, leaf, out, err)
}

fn devices(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::devices::list(global, leaf, out, err)
}

fn diagnostics(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::diagnostics::run(global, leaf, out, err)
}

fn pair(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::devices::pair(global, leaf, out, err)
}

fn stream_destinations(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::stream::destinations(global, leaf, out, err)
}

fn stream_app_credentials(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::stream::app_credentials(global, leaf, out, err)
}

fn stream_set_key(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::stream::set_key(global, leaf, out, err)
}

fn stream_clear_key(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::stream::clear_key(global, leaf, out, err)
}

fn stream_relay_config(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::stream::relay_config(global, leaf, out, err)
}

fn bio(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::bio::run(global, leaf, out, err)
}

fn security_audit(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::security::run(global, leaf, out, err)
}

fn mcp_list(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::mcp::list(global, leaf, out, err)
}

fn mcp_start(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::mcp::start(global, leaf, out, err)
}

fn app(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::app::run(global, leaf, out, err)
}

fn dashboard(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::serve::dashboard(global, leaf, out, err)
}

fn ui(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::serve::ui(global, leaf, out, err)
}

fn kb_areas(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::kb::areas(global, leaf, out, err)
}

fn schedule_remove(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::schedule::remove(global, leaf, out, err)
}

fn kb_course(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::kb::course(global, leaf, out, err)
}

fn kb_doctor(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::kb::doctor(global, leaf, out, err)
}

fn kb_query(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::kb::query(global, leaf, out, err)
}

fn search(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::kb::search(global, leaf, out, err)
}

fn readiness(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::readiness::run(global, leaf, out, err)
}

fn best_time(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::best_time::run(global, leaf, out, err)
}

fn post(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::post::run(global, leaf, out, err)
}

fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::run::run(global, leaf, out, err)
}

fn watch(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::watch::run(global, leaf, out, err)
}

fn schedule_run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::schedule_run::run(global, leaf, out, err)
}

fn backfill(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::backfill::run(global, leaf, out, err)
}

fn failures_retry(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::failures_retry::run(global, leaf, out, err)
}

fn preflight(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::preflight::run(global, leaf, out, err)
}

fn byo_set(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::byo::set(global, leaf, out, err)
}

fn generate_caption(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::generate::caption(global, leaf, out, err)
}

fn generate_ideas(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::generate::ideas(global, leaf, out, err)
}

fn kb_migrate_store(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::kb::migrate_store(global, leaf, out, err)
}

fn analytics_export(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::analytics::export(global, leaf, out, err)
}

fn plugins_list(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::plugins::list(global, leaf, out, err)
}

fn plugins_docs(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::plugins::docs(global, leaf, out, err)
}

fn schedule_install(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::schedule::install(global, leaf, out, err)
}

fn disconnect(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::disconnect::run(global, leaf, out, err)
}

fn suggest_caption(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::generate::suggest_caption(global, leaf, out, err)
}

fn transcript(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::transcript::run(global, leaf, out, err)
}

fn wizard(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::wizard::run(global, leaf, out, err)
}

fn setup(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::setup::run(global, leaf, out, err)
}

fn connect(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::connect::run(global, leaf, out, err)
}

fn update(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::update::run(global, leaf, out, err)
}

fn followers(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::followers::run(global, leaf, out, err)
}

fn media_fetch(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    commands::media::fetch(global, leaf, out, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_names_a_manifest_command() {
        for command in IMPLEMENTED {
            let path: Vec<String> = command.path.split(' ').map(str::to_string).collect();
            assert!(
                crate::parity::command_at(&path).is_some(),
                "`{}` is implemented but not in the parity manifest",
                command.path
            );
        }
    }

    #[test]
    fn paths_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for command in IMPLEMENTED {
            assert!(
                seen.insert(command.path),
                "`{}` is listed twice",
                command.path
            );
        }
    }

    #[test]
    fn every_entry_is_fully_described() {
        for command in IMPLEMENTED {
            assert!(
                !command.owner.trim().is_empty(),
                "{} has no owner",
                command.path
            );
            assert!(
                !command.note.trim().is_empty(),
                "{} has no note",
                command.path
            );
        }
    }
}
