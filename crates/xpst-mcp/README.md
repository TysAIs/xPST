# xpst-mcp

The MCP server: rmcp on stdio, serving the xPST tool surface.

The Python engine in `../../src/xpst/mcp/server.py` is the contract. This crate
is being built up to serve the same 47 tool names with the same input schemas
and the same semantics.

## The rule this crate exists to keep

> **The Rust surface may never claim a tool it does not implement.**

That is a structural property here, not a review checklist:

- Each tool row states its implementation: `Implementation::Ported(handler)` or
  `Implementation::Stub { reason }`. There is no third state.
- A stub can only return a typed failure —
  `{"ok": false, "error": "not_implemented", "tool": "...", "detail": "..."}`
  with `isError: true`. There is no code path from a stub to a success payload,
  so a client can never mistake "not ported yet" for "did nothing to do".
- Tool names and input schemas are **not written by hand**. They are captured
  from the Python registry into `tests/fixtures/python_tool_registry.json`, and
  the registry refuses to build if a row has no Python definition.

## Ported tools (local, no network)

Every tool here answers from files the engine already wrote, or writes one of
those files itself. None opens a socket. The four schedule writers are the
mutating half of that set and are all consent-gated — including
`xpst_schedule_pause`, which writes `schedule.paused.json` (see *Consent
tiering* below for why that differs from Python).

| Tool | Store | Notes |
|---|---|---|
| `xpst_config_show` | `$XPST_CONFIG_DIR/config.yaml` | Secrets masked by the ported masker (`xpst-config`). Returns the Python projection (`accounts.*`, `video`, `monitoring`, `schedule`). |
| `xpst_status` | `state.json` | `StateManager.get_statistics()` field-for-field, including the `historical`/`platform_health_note` honesty markers. |
| `xpst_rate_limit_status` | `rate_cooldowns.json` | `cooldown_report()`: idle records omitted, same duration strings, same fixed sentence. |
| `xpst_schedule_list` | `schedule.json`, `schedule.paused.json`, `schedule.json.paused-*` | Sorted entries with `scheduled_time_local`, pause state, and the snapshot note that stops an empty queue reading as "deleted". |
| `xpst_schedule_add` | writes `schedule.json` | `_handle_schedule_add`: `datetime.fromisoformat` on `scheduled_time` (its accept/reject set and its error sentences are the wire contract), the add-time route plan with readiness off, then `ScheduleManager.add`'s validation order and the UTC store write. A text post (no `video_path`) is stored as `content_type=text`. |
| `xpst_schedule_cancel` | writes `schedule.json` | `recovery_service.cancel_scheduled_post` verbatim: `ok` is `found`, `cancelled` only after a real removal, `POST_NOT_FOUND` on an unknown id. The CLI adds a `removed` key and an `entry_id` inside `error`; this tool does not. |
| `xpst_schedule_pause` | writes `schedule.paused.json` | `{"paused": true, "already_paused": …, paused_at, reason}` — the marker's own fields follow the two verdict keys, so a second pause reports the first reason. |
| `xpst_schedule_resume` | removes `schedule.paused.json` | `{"paused": false, "was_paused": …}`. Snapshots are left alone: deleting one would destroy the only copy of a renamed queue. |
| `xpst_providers` | captured provider catalog | Provider metadata only — no credentials, no network, no per-install state. |
| `xpst_readiness` | `config.yaml`, credential store, helper binaries | `build_readiness_report()`: the same checks, summary and role rows the CLI prints, wrapped in `{ok, contract_version, readiness}`. Compact render, as Python's handler does. |
| `xpst_security_audit` | `config.yaml`, credential file modes, env | `run_security_checks()`: every check reports what was observed; `dashboard_localhost` is `unobserved` because a CLI process never binds the socket. |
| `xpst_best_time` | `analytics.db` | `BestTimeAnalyzer`: `{platform, best_time}` for one platform, `{best_times}` for all. |
| `xpst_capabilities` | captured provider catalog + content contract | `canonical_provider_catalog()` projected to `name`/`display_name`/`roles`/`capabilities`/`state`/`docs_url`, plus `capability_document()` verbatim. Offline: every live-derived fact is `null`. |
| `xpst_followers` | `analytics.db` | `latest_followers()` + `follower_history(limit=7)`: per-platform count, growth and history, oldest first. |
| `xpst_activity` | `state.json` | `posted_videos.<id>.errors.<platform>` flattened to one row per (video, platform) with the `retry`/`review` action. Compact render, as Python's handler does. |
| `xpst_byo_app` | credential store, `config.yaml` | `byo_status()` / `byo_status_for_platform()`, plus the two writers (`store_byo_app` / `clear_byo_app`). The secret goes only to the encrypted store; the payload carries a 4-char id tail. Tiered per call: the status read is free, the two writers are gated because they rewrite `config.yaml`. |
| `xpst_preflight` | `config.yaml`, credential store, quota ledger, ffprobe | The composite: `resolve_targets`, `content_verdict`, `PostPreflightService.plan` and `build_route_plan` in one document. Never uploads, never touches the network. |
| `xpst_post` | `config.yaml`, credential store, quota ledger, ffprobe | `_handle_post()` with `dry_run: true`: the resolved destination set, the content verdict, the per-destination route plan, the ingest plan, the visibility advisories and the posting-window deferral, composed by `xpst-publish` into the pipeline's `plan`/`confirm`. Never uploads, never touches the network, never writes the limits ledger. The document is NOT the CLI's: a 100-character caption preview, no `items`/`target_source`/`visibility`/`video_mode`, a `plan` and an `error` object, `network_calls: false`, and every plan blocker (the CLI de-duplicates). Without `dry_run` it answers `not_implemented` — the provider adapters are tranche 5. |
| `xpst_auth_start` | captured provider registry | The human-only auth plan: `platform`, `status: human_action_required`, `browser_opened: false`, the `xpst connect <platform>` command and the provider's docs URL. Never opens a browser, never accepts a secret. Compact render, as Python's handler does. |
| `xpst_auth_status` | credential store, `config.yaml`, one identity request per platform | `_handle_auth_status()`: the same live collector the CLI uses, so an agent asking "is this account usable?" gets the honest badge plus the timestamp it was derived from. The verdicts come from `xpst_auth::probe::LiveProbe` — one request per platform, no retries, no token refresh — so a credentialed provider is proven rather than assumed; a credential shape the read-only endpoint cannot use (a browser cookie session) is `unsupported`, and a provider with no identity endpoint keeps the honest `unverified` placeholder. The document is NOT the CLI's: platforms are ordered by `token_state.PLATFORM_ORDER`, Messenger carries `auto_reply`, and Rumble is present here and absent from the CLI. |
| `xpst_setup_start` | `setup_transaction.json` | `SetupTransactionService.start_json()`: the shared resumable onboarding transaction, created from `selected_role_capabilities` (defaults to the five built-in role-capabilities) or returned as-is when one is already active. `indent=2, sort_keys=True`, as Python's handler does. |
| `xpst_setup_status` | `setup_transaction.json` | `status_json()`: the active transaction and its pending human actions, or `transaction: null` when there is none. Never creates one. |
| `xpst_setup_resume` | `setup_transaction.json` | `resume_json()`: step state, `step_updates`, caller-verified `readiness`, `finish_later` and an allowlisted `error` code. Completion is derived from readiness, never trusted from disk. |
| `xpst_setup_reset` | `setup_transaction.json` | `reset_json()`: deletes the transaction and every recovery copy, answering the `state: reset` document with the old id. |
| `xpst_cross_post_analytics` | `analytics.db` | `get_cross_post_analytics()`: one entry per source video with its per-platform breakdown, aggregated totals, engagement rate and tier. A missing metric keeps the total `null` and the group rate `null` — never a rate computed from a fabricated zero. |
| `xpst_analytics` | `analytics.db`, `state.json` | `_handle_analytics()` with `live=false`: `build_outcome_report()` over the ledger and the publish records, the ownership gate (YouTube fails closed — its check is a network call) and `_collection_status` from the persisted run ledger. `totals` is `null` for a platform with no metric-bearing owned post, and a row recorded during a failed collection stays visible but out of the totals. `live: true` answers `not_implemented`. |
| `xpst_health` | `config.yaml`, `state.json`, `quotas.json`, `rate_cooldowns.json`, credential files | `_handle_health()`: `check_health(include_platforms=False)` — sources, the canonical auth table, circuit breakers, state statistics, quotas and the persisted cooldown view. The CLI's `health` adds `sessions` and `network` on top; this tool serves neither, because the Python handler never adds them. A provider that HOLDS a credential is reported `unverified` (probe class `unverified`, badge `unknown`) rather than probed — the Rust engine has no live transport yet. |
| `xpst_publish_job` | writes `publish_jobs.json` | The unified publish job: one request envelope with the destination as a field, per-destination validation against the capability table, a durable state machine (`queued`/`scheduled` → `publishing` → `published`/`failed`, with the platform's own error preserved and `published` requiring evidence), and per-platform daily caps in the scheduler path. A cap DEFERS a job to the instant a slot frees; it never drops it. A create that would publish nowhere is an `isError` result carrying every refusal, never an empty job. Nothing here publishes: the job is the durable record a publisher acts on. |
| `xpst_disconnect` | credential store, `credentials/`, `sessions/`, `config.yaml` | `disconnect_platform()`: the platform's encrypted-store keys, its library-native plaintext file and its `sessions/*<platform>*` artifacts are removed, `accounts.<platform>.enabled` flips to false and the config is saved. An unknown platform returns the failure document before anything is touched. No platform-side revoke — Python does not call one either. |
| `xpst_delete` | `config.yaml`, `state.json` | `_handle_delete()`: the record resolution (an internal id, a platform post id, or a full post URL, resolved through `posted_to.<platform>.id`/`post_id`), the live guard, the dry run and the refusal documents. **A delete is a live action, so the pause is absolute and `XPST_ALLOW_LIVE_PUBLISH=1` is required**: a paused deployment deletes nothing, whatever the hour, and `dry_run` (which contacts nothing) is the only path that needs neither. The per-provider delete call is NOT ported — only Bluesky has one in this tree and there is no credential-to-adapter path for it on this surface — so a live delete reports the honest `DELETE_NOT_IMPLEMENTED` per destination and leaves the local record untouched: a delete that did not happen must not look like one that did. |
| `xpst_run` | `config.yaml`, credential store, `state.json`, source (yt-dlp child process or a local folder) | `_handle_run()`: the route resolver's own zero-destination refusal, the source fetch (`xpst-source`, which records a failure in `health.sources`), `filter_new`, then one publish per new video through the composition root. The document is the handler's own — `{ok, attempted, uploads, published, processed, exit_code, batch_status, failed_destinations, results}` with `results` the whole `CrossPostResult` — and `ok` is derived from the same per-platform `is_published` the engine's flags use, so a run where nothing published is never `ok`. `dry_run` serves `{dry_run, fetch_count, videos}` with a 100-character caption preview. |
| `xpst_backfill` | `config.yaml`, credential store, `state.json`, `downloads/` | `_handle_backfill()`: candidate selection over `posted_videos` (a destination is missing when its key is absent from `posted_to`; an EMPTY object is not missing), `<download_dir>/<video_id>.mp4` as the file, `max_count` applied after the source filter, then one publish per candidate to exactly its missing destinations, keyed on the FILE (`<stem>-<content_hash[:8]>`) as `post_manual` does. The document is `{attempted, successful, exit_code, batch_status, failed_destinations, results}`; `dry_run` is the handler's own `{dry_run, source, max_count, targets}` plan, which never resolves candidates. |
| `xpst_failures_retry` | `config.yaml`, credential store, `state.json`, `downloads/` | `recovery_service.retry_failed_post` verbatim: the side-effect-free plan (`VIDEO_NOT_FOUND` / `NO_RECORDED_FAILURE` / `NO_LOCAL_FILE` / `RETRY_FAILED`), one real upload to the named destination, `posted` true only when it accepted, and the dead-letter entry cleared on success. An `ok: false` payload is an `isError` result. |

Thirty-three ported, fourteen stubbed. Nothing is half-implemented: a tool is
either answering from a real local store or saying `not_implemented` with the
reason.

## Stubbed tools

Each one is listed in `registry.rs` with the reason it is not ported. Two
reasons appear here: the tool needs platform credentials or the network, or it
served a product that is not the cross-poster and was removed from the Rust tree
in M0.4 (the knowledge base, live chat and stream relay, the link-in-bio page,
the caption generator, transcript lookup, the Messenger auto-replier).

The rows stay in the registry even for the removed ones. The Python registry is
the contract and the frozen fixture still lists all 47 names, so an agent sees
the same surface it always did and gets an honest `not_implemented` instead of
`unknown_tool` for the ten this engine no longer carries.

| Tool | Why it is a stub |
|---|---|
| `messenger_send` | sends through the Meta Graph API |
| `xpst_messenger_check_comments` | reads and replies on the Meta Graph API |
| `messenger_set_rules` | the Messenger auto-replier is not a cross-poster and was removed from the Rust tree in M0.4 |
| `kb_add` | the knowledge base was removed from the Rust tree in M0.4 |
| `kb_query` | the knowledge base was removed from the Rust tree in M0.4 |
| `kb_organize` | the knowledge base was removed from the Rust tree in M0.4 |
| `kb_areas` | the knowledge base was removed from the Rust tree in M0.4 |
| `xpst_search` | knowledge-base search was removed from the Rust tree in M0.4 |
| `xpst_transcript` | transcript lookup belongs to the knowledge base, which was removed from the Rust tree in M0.4 |
| `xpst_bio_get` | the link-in-bio page is not a cross-poster concern and was removed from the Rust tree in M0.4 |
| `xpst_chat` | live-chat ingest is not a cross-poster concern and was removed from the Rust tree in M0.4 |
| `xpst_stream` | live-stream relay is not a cross-poster concern and was removed from the Rust tree in M0.4 |
| `xpst_suggest_caption` | the caption generator is not a cross-poster concern and was removed from the Rust tree in M0.4 |
| `xpst_generate_ideas` | the idea generator is not a cross-poster concern and was removed from the Rust tree in M0.4 |

That list is not a promise that they will be ported in that order. It is the
current truth, and the parity test fails if this document and the registry
disagree about the ported set.

## Consent tiering

Ported from `_guardrail_block()` in the Python server, message for message.

- Every tool carries a `Consent` tier, and the tier is decided by **what the
  handler actually does** — not by what the Python registry happens to list. A
  tool that writes to disk is gated even when Python left it out of
  `_MUTATING_TOOLS`, because `XPST_MCP_READONLY=1` is a promise that the server
  cannot change the operator's profile, and a tool that rewrites `config.yaml`
  breaks it whether or not the write reaches a platform.
- `guard::MUTATING_TOOLS` is still the Python `_MUTATING_TOOLS` set, asserted
  against that source by the parity test — it is the *documented* contract, not
  the enforced tier. The parity test allows a tool to be gated **harder** than
  Python gates it, never less, and names each divergence with the write that
  justifies it.
- Several tools are tiered per **call**, by a predicate over their own arguments
  (`Consent::ReadOnlyWhen`), so the guard reads the same field the handler
  branches on:
  - `xpst_publish_job`: `action: "status"`/`"list"` read the local job ledger;
    `create`/`cancel` — and any call whose `action` is absent or unrecognised —
    are gated.
  - `xpst_run`, `xpst_post`, `xpst_backfill`, `xpst_delete`,
    `xpst_failures_retry`: `dry_run: true` only. A non-boolean truthy value is
    NOT a dry run, because the handlers read it with `as_bool()`.
  - `xpst_analytics`: `live: false` only.
  - `xpst_byo_app`: a status read only. `app_id`/`app_secret`/`clear` write the
    credential store and `config.yaml`, so they are gated.
- `XPST_MCP_READONLY=1` refuses every gated call outright. It does not refuse
  reads, so the per-call read halves stay available under it.
- Without `XPST_MCP_ALLOW_MUTATIONS=1`, gated calls are refused by default.
- `XPST_MCP_REQUIRE_CONFIRM=1` allows them only when the call carries
  `"confirm": true`.
- The guard runs **before** dispatch, so a refused call never reaches a handler.
- **Read-only mode also confines the reads that write.** The guard refuses the
  write tools, but several reads have a write on their normal path: `config()`
  materializes a first-run `config.yaml`, the quota ledger is converged and
  re-saved, and `analytics.db` is created and migrated on open. Under
  `XPST_MCP_READONLY=1` the server hands handlers a read-only `ToolContext`,
  which skips each of those and answers from what is already on disk.
- **Gated harder than Python, deliberately:** `xpst_byo_app`,
  `xpst_setup_start`, `xpst_setup_resume`, `xpst_setup_reset`,
  `xpst_schedule_pause` and `xpst_analytics`'s live half. Python's carve-outs
  ("stopping posts is always safe", "first-run setup happens before an operator
  opts into mutations") are about the POSTING consent; they are wrong about the
  WRITE, which is what a read-only server promises to prevent.
  `xpst_setup_status` only reads and stays free.

## Per-destination failures are error results

A call that attempted at least one destination and published none is an
`isError` result carrying the handler's own document, so an agent that only
checks `isError` cannot read a failed run as a completed one. This covers
`xpst_run`, `xpst_backfill`, `xpst_post`, `xpst_delete` (nothing removed),
`xpst_disconnect` (unknown platform) and the live-publish guard refusals. A run
that published at least one destination stays a success with a `partial` status,
and a run with nothing to do stays a success — nothing failed.

## Tests

| File | What it proves |
|---|---|
| `tests/parity.rs` | Rust names equal the Python names, in order; the fixture is not stale; every implemented schema has `additionalProperties: false`; consent tiers match `_MUTATING_TOOLS`; every stub answers `not_implemented`; the ported set is this README's set. |
| `tests/guard.rs` | Default denial, read-only precedence, confirm-per-call, and which tools are gated. |
| `tests/consent.rs` | The audit's acceptance test: read-only mode refuses every audited writer and leaves the profile byte-identical, full mode still performs each write, the reads that write are confined, and a per-destination failure is an `isError` result. |
| `tests/tools.rs` | Each ported tool against a fixture store: masking, statistics, cooldowns, schedule ordering/pause/snapshots, provider catalog. |
| `tests/stdio_smoke.rs` | The real binary speaks MCP: initialize, tools/list (47 tools), a successful call, a consent refusal, and a `not_implemented` refusal. |

The parity test reads `../../src/xpst/mcp/server.py` directly — no Python
interpreter, no installed package, no network — so it runs in any `cargo test`.

Prove it can fail: rename a tool in `registry.rs`, or flip a tool's `Consent`,
or set a schema's `additionalProperties` to `true` in the fixture, and the
corresponding test goes red.

### Regenerating the fixtures

The fixtures were captured by `scripts/capture_mcp_tool_registry.py`, which was
removed with the parity harness (M0.2). They are frozen: the parity test still
holds the Rust registry to them, but there is no regeneration path until the
Python engine is deleted at M3. Never hand-edit them.

## Running

```bash
cargo run -p xpst-mcp          # MCP over stdio, XPST_CONFIG_DIR honoured
```

Diagnostics go to stderr; stdout carries MCP messages only. The HTTP API is out
of scope for this crate.

## Known divergences from Python (deliberate, documented)

- `xpst_config_show` reports `not_found` when there is no `config.yaml`. The
  Python tool renders its in-memory default config; those defaults are not
  ported, and inventing them would be a fake payload.
- `xpst_readiness`'s `python` row reports the Rust engine instead of a Python
  version (a Rust binary has no interpreter to version). The row keeps its id,
  label, severity and `ok`, so the summary and the blocking list are unaffected;
  the protocol fixture masked `message`/`details` for that one row, exactly as
  `local_surface.json` did before both fixtures were removed with the parity
  harness (M0.2).
- The Python server initializes its engine at startup, which creates
  `credentials/` and `backups/` before the first tool call; the Rust server has
  no engine. The protocol fixture (removed with the parity harness in M0.2)
  seeded those two folders so the readiness `directories` row was the same
  document on both engines.
- `xpst_capabilities` serves the OFFLINE catalog: `state` is what the config and
  the credential store say, and every live-derived fact (`authenticated`,
  `session_valid`, `live_checked`, `probe_*`) is `null` rather than `false`.
  `xpst auth status` is the surface that probes.
- `xpst_transcript`'s filename-substring fallback sorts the directory listing
  before taking the first match. `os.listdir` order is filesystem order, so
  Python's "first match" is not reproducible; a single match is identical.
- `xpst_activity` renders a non-string `last_attempt` as its JSON text when
  sorting. Python compares the raw value and raises `TypeError` on a mixed-type
  ledger, which no shipped writer produces.
- `xpst_chat`'s `read: true` and `xpst_stream`'s `include_live: true` are the
  network halves (live chat transports; Twitch/Kick live status). Both answer a
  typed `not_implemented` naming the reason instead of a payload with the key
  silently missing — an empty `messages` list would read as a quiet chat.
- The argument-shape guard ports **both** halves of `_argument_shape_block`.
  The path half (`path_guard.confine_media_path`): a `media_path`/`media_paths`/
  `video_path`/`carousel_paths`/`file_path`/`path`/`output_path` argument outside
  the config dir, the user's media folders, the system temp dir or
  `XPST_MEDIA_ROOTS` is refused before dispatch. The URL half
  (`xpst_surface::net_guard`): a `url`/`webhook_url`/`callback_url`/
  `source_url`/`media_url`/`source` argument that contains `://` is parsed with
  the WHATWG `url` crate and refused when its scheme is not http(s), it embeds
  credentials, its hostname means this machine or a metadata service, or it
  resolves to any non-public address (loopback, link-local, private,
  carrier-grade NAT, reserved, multicast, unspecified, or a cloud metadata
  endpoint).
  The two halves are independent — `XPST_MCP_ALLOW_ANY_PATH` scopes to paths
  only, so loosening the media root cannot disarm SSRF protection.
- The URL half's resolver is bounded. `ToSocketAddrs` blocks with no timeout, so
  a hostile hostname would park the stdio server. `SystemResolver` runs the
  lookup on a worker thread with a 5 s bound and an in-flight cap, and a timeout
  answers `Could not resolve host: …` — fail-closed, same wire document.
- The URL half only ever sees a URL on the tools whose schema declares one:
  `xpst_backfill` (`source`), plus `kb_add` — a stub since M0.4, but its schema
  still declares `source` and the guard runs before dispatch, so the row stays
  honest. `xpst_run` also declares `source`, but its schema pins an `enum` of
  platform names, so the SDK rejects a URL there before the guard runs. An argument the schema does not declare never
  reaches the guard at all — the Python SDK answers
  `Input validation error: Additional properties are not allowed` first.
- `xpst_setup_*` reproduces a Python quirk rather than fixing it: `_reconcile`
  reads `readiness.get(role)` with the *role* name (`source`,
  `video_destination`) while the document keys are the plural ones (`sources`,
  `video_destinations`), so the top-level `readiness.verified_at` is always
  `null`. The per-entry `verified_at` is the field that carries the fact, and it
  is compared.
- `xpst_setup_*`'s transaction file is written with `sort_keys=True, indent=2`
  and a recovery copy (`.bak`) on every save, including the first. The protocol
  fixture masked the clock and the random `transaction_id` at any depth — a
  `null` was left alone, so "never stamped" was still compared. The fixture was
  removed with the parity harness in M0.2.
- `xpst_auth_start` serves the static plan from the captured provider registry.
  It is not the auth *flow*: `xpst connect` (which opens a browser and exchanges
  a code) is still a stub, and this tool never claims otherwise.
- The served schemas come from the captured fixture, so they tracked Python by
  regeneration rather than by parallel hand-editing.
- `messenger_set_rules` and `xpst_disconnect` both persist through
  `XPSTConfig.save()`, which rebuilds the WHOLE `config.yaml` from the dataclass
  model. The writer is `xpst_surface::config_save`, held to a frozen capture of
  the shipped engine over nine profiles and 70 `XPST_*` overrides
  (`crates/xpst-surface/tests/fixtures/config_save.json`; the capture script was
  removed with the parity harness in M0.2). Three consequences an
  operator can see:
  - **`save()` no longer drops fields the model has and it does not serialize.**
    The shipped engine deleted `accounts.messenger.comment_reply_enabled`/
    `comment_platforms`, `accounts.rumble`, `accounts.mastodon`,
    `accounts.x.api_key`/`api_secret`/`access_token`/`access_token_secret`/
    `bearer_token`/`password`, the app secrets and
    `video.encoding.youtube.two_pass`/`hw_encoder` on every save
    (`config_save::DROPPED_BY_SAVE` records the set). Because `xpst_disconnect`
    rewrites the whole file to flip one boolean, that made disconnecting one
    platform destroy every other platform's credentials. The Rust writer
    re-attaches every key the file has and the model does not, so a save never
    drops a key it did not write — the one deliberate divergence from the
    Python bytes, pinned by `crates/xpst-surface/tests/config_save_preserves.rs`.
    The `XPST_*` override for a field with no slot in the model still has no
    effect on the file, because there is nothing to write it into.
  - **A partial nested block resets its siblings.** `video.encoding.<p>`,
    `reliability`, `monitoring` and `schedule` are rebuilt as
    `ClassName(**block)`, so a `video.encoding.youtube: {resolution: 1080}`
    block saves every other encoding field as `null` — the dataclass default,
    not the shipped preset.
  - **`bool()` is truthiness, not parsing.** `first_run_complete: "false"` and
    `anti_bot.caption_variation: "false"` both save as `true`.
- `xpst_disconnect` sorts the `sessions/*<platform>*` matches before removing
  them. Python's `Path.glob` yields in directory order, so its `removed` list
  order is not reproducible; a single match is identical.
- `xpst_disconnect` does not revoke anything platform-side. Python does not call
  a revoke endpoint either, so a token already handed to a vendor stays valid
  until it expires — the tool removes the LOCAL credentials and disables the
  account, which is what its description says.
- `config_save`'s `_validate` runs at save time and reports Python's
  `Configuration errors:` sentence. Python validates in `load()`, so an invalid
  config fails the server at STARTUP there and fails the call here. The deleted
  `mcp_stdio.json` fixture never held an invalid config, so the two engines
  agreed on every scenario it replayed; nothing compares the two engines now
  (the fixture went with the parity harness in M0.2).

## Dependencies

`rmcp` is the approved first-party SDK (`docs/technical/licence-policy.md`) and
is pinned to **3.11.0**. The pin is exact rather than a caret range because what
an MCP client sees — negotiated spec version, tool schemas, result shape — is
this project's primary agent surface, so an SDK upgrade should be a reviewed diff,
not something a lockfile refresh can do on its own.

3.11.0 is deliberate on two counts. It is the newest 3.x, and it is the first
line that carries both advisory fixes (1.4.0 for the Streamable HTTP server
transport, 3.9.0 for the HTTP clients), so the two ignores this crate used to
justify are gone. The negotiated protocol set is *not* left to the SDK default:
`server::SUPPORTED_PROTOCOL_VERSIONS` names the four `initialize`-handshake
generations explicitly, and `tests/stdio_smoke.rs` pins the matrix from the
client's side.

`jiff` renders `scheduled_time_local` in the entry's own zone, as Python does,
and reads rate-limit cooldown instants. It is Unlicense/MIT and reaches the IANA
database through the platform's zoneinfo files, with a bundled copy on targets
that have none (Windows) — which matters because the crate it replaced,
`chrono-tz`, carried the zone *data* and was flagged unmaintained, so its rules
would have frozen at the last release.

### Advisories

This crate no longer carries an ignored advisory. rmcp 0.11.0 had two, both for
the **Streamable HTTP** transports (RUSTSEC-2026-0189, DNS rebinding in the HTTP
server transport; RUSTSEC-2026-0462, unbounded response buffering in the HTTP
clients), and both are fixed in 3.11.0. This crate still enables only `server` +
`transport-io` and speaks stdio — rmcp's defaults enable neither HTTP transport —
so no HTTP listener or HTTP client is compiled in either way, and
`crates/xpst-core/tests/advisory_policy.rs` fails the build if that ever changes.

The advisory policy lives in `deny.toml`, argued in full in
`docs/technical/security-advisories.md`; `.cargo/audit.toml` carries the same
decisions for `cargo audit`. `crates/xpst-core/tests/advisory_policy.rs` fails the
build if this crate ever enables one of the HTTP transports, so the stdio-only
argument cannot go stale silently.
