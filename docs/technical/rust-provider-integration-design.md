# Rust provider-adapter integration design

**Status**: design, for approval. No behaviour change, no stub flipped.
**Scope**: the 16 network CLI commands and the 9 network MCP tools that are still
`stub` in the Rust engine — what already exists behind them, what is genuinely
missing, and the order in which to close the gap.
**Evidence base**: every `path:line` in this document resolves at
`c2a6953ffede3f738b849bb10bb4852878915ea9` (the commit this branch was cut from).
Re-resolve them with the command in [Appendix A](#appendix-a--re-resolving-the-evidence).

> **Superseded in part by M0.6.** `crates/xpst-authflow` and `crates/xpst-verify`
> are gone: the acquisition flows and the ban-risk registry are `xpst-auth::flow`,
> the live read-only probes are `xpst-auth::probe`, and the one OAuth 1.0a signer is
> `xpst-provider::oauth1`. Every `crates/xpst-authflow/...` and
> `crates/xpst-verify/...` path below therefore names a file that has moved (the
> module and line survive; the crate prefix does not), and the two-store comparison
> in §2.1 is now history — the Argon2id store was deleted, so `xpst-auth` is the
> only store on the profile path. The analysis is otherwise unchanged.
>
> **Superseded in part by M0.4.** The knowledge base, live chat and stream relay,
> the link-in-bio page, the caption generator, transcript lookup and the Messenger
> auto-replier were removed from the Rust tree, together with `crates/xpst-app` and
> `crates/xpst-provider-meta`. Rows 3, 7, 14 and 15 below and the Messenger rows in
> §1.3 therefore cite modules that no longer exist: those commands are now plain
> `NOT_IMPLEMENTED` stubs with no Rust half at all, and they are out of scope for
> the cross-poster. The rest of the document is unchanged and still describes the
> gap it was written to describe.

This document does not authorise a live publish. Posting stays paused; a Rust
publishing path is proven with fixtures and a dry run until the operator says
otherwise.

---

## 0. The one-paragraph answer

The Rust side is not empty, but it is **not connected**. Four provider crates
implement real publish protocols against a transport seam
(`crates/xpst-provider-youtube/src/upload.rs:1207`,
`crates/xpst-provider-x/src/client.rs:285`,
`crates/xpst-provider-instagram/src/publish.rs:250`,
`crates/xpst-provider-bluesky/src/provider.rs:321`), the pipeline implements
plan → confirm → publish with a durable journal
(`crates/xpst-pipeline/src/pipeline.rs:281`), and the limits crate implements the
pacing policy (`crates/xpst-limits/src/decision.rs:258`). **No crate in the CLI or
MCP dependency graph depends on any provider crate, and neither depends on
`xpst-pipeline`** — only `xpst-api` does
(`crates/xpst-api/Cargo.toml:21`). So the delta is not "write the adapters". It is:

1. a **composition root** that turns a request into pipeline intents and pipeline
   intents into provider calls, reachable from both `xpst-cli` and `xpst-mcp`;
2. **four adapters** implementing `DestinationPublisher`
   (`crates/xpst-pipeline/src/provider.rs:113`) over the existing provider
   clients — today only a test fake implements it
   (`crates/xpst-pipeline/src/fake.rs:267`);
3. **three shared seams** that are wrong or missing and would make a naive port
   diverge silently: the credential store (two incompatible stores write the same
   file path), the cooldown ledger (two incompatible files), and the anti-bot
   posting window (not ported at all);
4. **the source half** (`crates/xpst-source/src/lib.rs:1` is a five-line stub),
   without which `run`, `watch`, `backfill` and `schedule run` cannot exist.

**Coverage today: 2 of 25 network surfaces are implemented (`post` and
`xpst_post`, live on Bluesky, YouTube and X — `PUBLISHABLE` has three entries);
6 are partial with a named gap; 17 are absent.** The fraction is stated in §1.4.

---

## 1. Coverage matrix

### 1.1 How a surface is classified

| Class | Meaning |
|---|---|
| **implemented** | The Rust engine runs the command/tool. While the parity harness existed (removed in M0.2) its payload was also byte-compared with the Python engine; no row is byte-compared any more, so the class now means "ported and covered by the Rust-side tests". |
| **partial** | A real component of the behaviour exists in a Rust crate, but the command/tool cannot be served: the missing piece is named in the row. |
| **absent** | No Rust component implements the behaviour. |

A `stub` ledger row is not automatically "absent": `auth` is a stub whose local
branches are ported (`crates/xpst-cli/src/commands/auth.rs:51`), and `post` is a
stub whose planning half is ported and tested. That distinction is the whole point
of this section.

### 1.2 The 16 network CLI commands

Ledger source: `docs/technical/rust-parity-ledger.md:7` at `c2a6953` (**73 of 88**
implemented; the ledger itself was removed with the parity harness in M0.2, so
re-read it with `git show c2a6953:…` as Appendix A does; it read 69 when this
section was written, and the four that moved —
`dashboard`, `ui`, `post` and `xpst_post` — are the local stubs and the publish
seam this card completes). The 15 remaining stubs are enumerated in the table
below. Dispatch: a command with no `IMPLEMENTED`
entry answers `NOT_IMPLEMENTED`
(`crates/xpst-cli/src/lib.rs:162`, `crates/xpst-cli/src/exit.rs:23`).

| # | Command | Rust module(s) that exist | Python counterpart | Class | The missing piece |
|---|---|---|---|---|---|
| 1 | `auth` | `crates/xpst-cli/src/commands/auth.rs:51` (local branches only); `crates/xpst-auth/src/probe.rs:37` (offline probe); `crates/xpst-authflow/src/flow.rs:367` (loopback), `:444` (headless paste), `:526` (app password) | `src/xpst/cli.py:3599` → `src/xpst/connect.py:2052` | **partial** | The network half: `auth status` needs a live `ProbeSource` (only `OfflineProbe` exists, `crates/xpst-auth/src/probe.rs:360`); `auth <platform>` needs the token-endpoint POST that `crates/xpst-authflow/src/flow.rs:285` only *prepares* |
| 2 | `backfill` | `crates/xpst-pipeline/src/pipeline.rs:281` (publish), `crates/xpst-state/src/manager.rs:101` (state) | `src/xpst/cli.py:1921` → `src/xpst/engine.py:1325` | **absent** | Candidate selection over `posted_videos` (which destinations are missing) and the publish path itself |
| 3 | `chat timeline` | *(removed in M0.4 — was `crates/xpst-surface/src/chat.rs:179`, readiness only)* | `src/xpst/cli.py:8557` → `src/xpst/chat/aggregate.py:444` | **absent** | The three vendor readers (Twitch/Kick/YouTube chat) and the merge; the Rust chat surface only reports *readiness* |
| 4 | `delete` | `crates/xpst-state/src/manager.rs:228` (`remove_post`), `:259` (tombstone); `crates/xpst-provider-bluesky/src/provider.rs:473` (the only provider delete) | `src/xpst/cli.py:4541` → `src/xpst/engine.py:1393` | **absent** | A per-provider delete contract (YouTube/X/Instagram have none) and the id-resolution + confirmation guard |
| 5 | `failures retry` | `crates/xpst-state/src/manager.rs:174` (`record_failure`) | `src/xpst/cli.py:5756` → `src/xpst/services/recovery_service.py:196`, `:289` | **absent** | Target resolution (video + platform → local file) and the re-publish |
| 6 | `health` | `crates/xpst-limits/src/cooldowns.rs:60` (cooldown view), `crates/xpst-auth/src/canonical.rs:312` (auth table), `crates/xpst-state` (statistics) | `src/xpst/cli.py:2322` → `src/xpst/engine.py:1840` | **partial** | The command handler itself, plus five of the eight blocks Python assembles: source health, circuit breakers, quota status, stored-session ages (`src/xpst/cli.py:88`) and the network probe. Only `platforms`, `rate_limit_cooldowns` and `state` have Rust producers |
| 7 | `messenger check-comments` | *(removed in M0.4 — was `crates/xpst-provider-meta/src/lib.rs:1`, a five-line stub)* | `src/xpst/cli.py:5128` → `src/xpst/platforms/messenger.py:528` | **absent** | The whole Meta messaging adapter (Graph `/me/messages`, comment scan, reply rules) |
| 8 | `onboard` | `crates/xpst-surface/src/setup_transaction.rs` (the `setup`/`wizard` transaction, ported) | `src/xpst/cli.py:2894` → `src/xpst/connect.py:2013` | **partial** | `test_connections` (live) and the delegation to `connect`; the resumable transaction underneath is already ported and byte-compared (the comparison was made while the parity harness existed; `crates/xpst-surface/tests/setup_transaction.rs` is Rust-only now, zero `include_str!`, removed with the harness in M0.2) |
| 9 | `post` | `crates/xpst-publish/src/live.rs:1` (the composition root), `crates/xpst-publish/src/bluesky.rs:1` (the `DestinationPublisher`), `crates/xpst-publish/src/state_sink.rs:1` (`state.json`), `crates/xpst-publish/src/defer.rs:1` (the posting window) | `src/xpst/cli.py:1096` → `src/xpst/services/post_service.py:244`, `src/xpst/services/upload_service.py:94` | **implemented** (Bluesky) | Text posts publish through the pipeline and write `state.json`; the live document was replayed from `crates/xpst-publish/tests/fixtures/python_post_live.json` (17 of 20 rows byte-compared; the three recorded-divergence rows are pinned Rust-side by `crates/xpst-publish/tests/live_branches.rs`). The fixture and its replay were removed with the parity harness in M0.2; `live_branches.rs` is now the whole of that coverage. Media encode (no Rust encoder exists) and the YouTube/X/Instagram adapters are tranche 6 |
| 10 | `refresh-tokens` | `crates/xpst-authflow/src/flow.rs:285` (request params), `crates/xpst-auth/src/credentials.rs:150` (store write) | `src/xpst/cli.py:4268` → `src/xpst/token_refresh.py:350` | **absent** | The token-endpoint POST, the due-token selection, and the bounded retry/deadline policy |
| 11 | `run` | `crates/xpst-pipeline/src/pipeline.rs:281` | `src/xpst/cli.py:641` → `src/xpst/engine.py:552` | **absent** | The source fetch (`crates/xpst-source/src/lib.rs:1` is a stub), the pidfile guard, and `post` |
| 12 | `schedule run` | `crates/xpst-state/src/schedule.rs:61` (listing) | `src/xpst/cli.py:6710` → `src/xpst/schedule_manager.py:280` | **absent** | `get_due()` (no Rust equivalent — the schedule module lists, adds, pauses and resumes but never selects due entries) and `post` |
| 13 | `serve` | `crates/xpst-api/src/app.rs:501` (`serve`), `:324` (`build_router`); the `dashboard`/`ui` commands now run that router from `xpst-cli` | `src/xpst/cli.py:4639` → `src/xpst/serve.py:310` | **partial** | The socket half is now proven (`dashboard`/`ui` are implemented and byte-compared by a process harness), but `serve` itself is still a stub: no scheduler loop, and no publisher registry population — `with_publisher` (`crates/xpst-api/src/app.rs:204`) is only called from tests (`crates/xpst-api/tests/publish_pipeline.rs:56`) |
| 14 | `stream fetch-key` | *(removed in M0.4 — was `crates/xpst-surface/src/stream.rs:935`, destination report)* | `src/xpst/cli.py:8155` → `src/xpst/stream/ingest.py:926` | **absent** | The per-vendor ingest-key fetch (YouTube liveStream, Facebook live video) |
| 15 | `stream live` | *(removed in M0.4 — was `crates/xpst-surface/src/stream.rs:935`)* | `src/xpst/cli.py:8320` → `src/xpst/stream/ingest.py:1064` | **absent** | The per-vendor "who is live" query |
| 16 | `watch` | `crates/xpst-pipeline/src/pipeline.rs:281` | `src/xpst/cli.py:797` | **absent** | The loop, the interval policy, and `run` |

### 1.3 The 9 network MCP tools

Registry source: `crates/xpst-mcp/src/registry.rs:137` (`ENTRIES`), counted by
`ported_count`/`stub_count` (`:563`, `:570`) and pinned at 47 tools by
`crates/xpst-mcp/tests/parity.rs:106`. A stub answers a typed
`not_implemented` (`crates/xpst-mcp/src/lib.rs:1` module docs).

| # | Tool | Rust module(s) that exist | Python counterpart | Class | The missing piece |
|---|---|---|---|---|---|
| 1 | `xpst_run` | as `run` | `src/xpst/mcp/server.py:303` → `:1762` | **absent** | Source fetch + `post` |
| 2 | `xpst_post` | as `post` | `src/xpst/mcp/server.py:343` → `:1864` | **partial** | The composition + adapters; the tool's own refusal envelope is ported (`src/xpst/services/post_service.py:244`) |
| 3 | `xpst_failures_retry` | as `failures retry` | `src/xpst/mcp/server.py:754` → `:2515` | **absent** | Target resolution + re-publish |
| 4 | `xpst_health` | as `health` | `src/xpst/mcp/server.py:787` → `:2225` | **partial** | The same missing blocks as the CLI command |
| 5 | `xpst_backfill` | as `backfill` | `src/xpst/mcp/server.py:820` → `:2268` | **absent** | Candidate selection + publish |
| 6 | `xpst_auth_status` | `crates/xpst-auth/src/canonical.rs:312`, `crates/xpst-auth/src/badges.rs:410` | `src/xpst/mcp/server.py:866` → `:2930` | **partial** | The live probe (the tool's contract is "a live check with its timestamp", which `OfflineProbe` cannot satisfy) |
| 7 | `xpst_delete` | as `delete` | `src/xpst/mcp/server.py:1051` → `:3380` | **absent** | Per-provider delete + the local-record removal |
| 8 | `messenger_send` | *(removed in M0.4 — was `crates/xpst-provider-meta/src/lib.rs:1`)* | `src/xpst/mcp/server.py:1086` → `:3311` | **absent** | The Meta messaging adapter |
| 9 | `xpst_messenger_check_comments` | *(removed in M0.4 — was `crates/xpst-provider-meta/src/lib.rs:1`)* | `src/xpst/mcp/server.py:1122` → `:3350` | **absent** | The comment scan + reply rules |

### 1.4 The counts, added up

| Surface | Implemented | Partial | Absent | Total |
|---|---|---|---|---|
| CLI network commands | 1 (`post`) | 4 (`auth`, `health`, `onboard`, `serve`) | 11 | **16** |
| MCP network tools | 1 (`xpst_post`) | 2 (`xpst_health`, `xpst_auth_status`) | 6 | **9** |
| **Total** | **2** | **6** | **17** | **25** |

**2 of 25 network surfaces are implemented (`post` and `xpst_post`, live on
Bluesky, YouTube and X). 6 of 25 (24 %) have a ported component set with a named gap. 17 of 25
(68 %) are absent.**

The 6 partials are not evenly distributed: `post`'s completion is the
prerequisite for **8 of the 17 absent surfaces** — the CLI `run`, `watch`,
`backfill`, `schedule run` and `failures retry`, and the MCP `xpst_run`,
`xpst_backfill` and `xpst_failures_retry`. That is why `post` was tranches 4 and
5 rather than tranche 1: it is the highest-leverage single component in the plan,
and it is also the one that spends money.

### 1.5 What is genuinely strong already

Measured on this tree, not estimated:

| Crate | Source lines | Test lines | What it proves |
|---|---|---|---|
| `xpst-provider-youtube` | 3,027 | 1,901 | The resumable `videos.insert` protocol: chunking, 308 resume from the server's `Range`, `Retry-After` honoured, `invalid_grant` → re-auth, quota-403 vs policy-403 (`crates/xpst-provider-youtube/tests/upload_protocol.rs:299`, `:380`, `:539`, `:619`) |
| `xpst-provider-x` | 3,047 | 1,277 | Chunked media upload, OAuth 1.0a signing, cost preflight, cross-account duplicate refusal (`crates/xpst-provider-x/src/client.rs:285`) |
| `xpst-provider-instagram` | 3,014 | 1,376 | Container → publish → poll, and the unconfirmed-container reconcile (`crates/xpst-provider-instagram/src/publish.rs:648`, `crates/xpst-provider-instagram/tests/unconfirmed.rs:206`) |
| `xpst-provider-bluesky` | 2,783 | 1,284 | The reference provider: publish, honest readback, delete, content-derived record key (`crates/xpst-provider-bluesky/src/provider.rs:423`, `:473`, `crates/xpst-provider-bluesky/src/rkey.rs:45`) |
| `xpst-pipeline` | 3,363 | 1,835 | Plan → confirm → publish with a durable journal, attempt leases, and the outcome vocabulary (`crates/xpst-pipeline/src/pipeline.rs:281`) |
| `xpst-limits` | 3,026 | 1,367 | The pacing policy as a pure decision function plus a durable, cross-process ledger (`crates/xpst-limits/src/decision.rs:258`, `crates/xpst-limits/src/store.rs:315`) |

`cargo test --workspace` on this tree: **1,257 passed, 0 failed** (133 result
lines, doc-tests included). That is the baseline this design builds on.

---

## 2. The seams that are not per-provider

These are shared by every command in §1 and are where a naive port diverges. Two
of the three are **actively wrong today**, not merely unported.

### 2.1 Credential store: two stores, one file path

There are two Rust credential stores and they are not the same format:

| | `xpst-auth::credentials` | `xpst-authflow::storage` |
|---|---|---|
| Path | `<config>/credentials/<key>.enc` (`crates/xpst-auth/src/credentials.rs:57`) | `<config>/credentials/<key>.enc` (`crates/xpst-authflow/src/storage/encrypted_file.rs:237`) |
| Format | Fernet: `version(1)‖timestamp(8)‖iv(16)‖ciphertext‖hmac(32)`, scrypt-derived key (`crates/xpst-auth/src/credentials.rs:150`) | JSON envelope `{"version":1,"kdf":"argon2id",…}`, XChaCha20-Poly1305 (`crates/xpst-authflow/src/storage/encrypted_file.rs:63`) |
| Key material | `.fallback_secret` + `.fallback_salt`, raw bytes | `.fallback_secret`, a passphrase string (`crates/xpst-authflow/src/storage/encrypted_file.rs:292`) |
| Python-compatible | **yes** — `crates/xpst-auth/src/credentials.rs:425` pins a decrypt of a Python-written entry | **no** |

The Python engine writes the Fernet form (`src/xpst/utils/credentials.py:76`,
key derivation at `:251`). So `xpst-auth` is the compatible store and
`xpst-authflow` is a second, incompatible one **writing the same path**.

This is not theoretical. Measured on this tree with a scratch profile written by
the shipped Python `CredentialStore`:

```
$ python write_python_store.py ./profile     # shipped xpst.utils.credentials
entry: profile/credentials/probe_key.enc
first 16 bytes: b'gAAAAABrDdHjRL3k'
is fernet: True   is json: False

$ XPST_PROBE_PROFILE=./profile cargo test -p xpst-auth --test probe_fernet
keys: ["probe_key"]
READ OK: {"access_token": "probe-value"}          # xpst-auth reads it

$ XPST_PROBE_PROFILE=./profile cargo test -p xpst-authflow --test probe_fernet
starts with gAAAAA: true   starts with {: false
READ ERROR: could not access …/credentials/.fallback_secret: stream did not contain valid UTF-8
```

And the round trip the other way works, which is what makes `xpst-auth` the
right survivor:

```
$ cargo test -p xpst-auth --test probe_write     # writes rust_written.enc
$ python read_back.py ./profile                  # shipped Python store
keys: ['probe_key', 'rust_written']
rust_written: {"access_token": "from-rust"}
```

**Consequence for the port.** `crates/xpst-verify/src/credentials.rs:150` opens
the store through `xpst-authflow` with `StoragePolicy::EncryptedFileOnly`. On a
real profile — which the Python engine wrote — that read fails. Any command that
adopts the `xpst-verify` credential path inherits the bug. `refresh-tokens` and
`auth status` are exactly those commands.

**Decision required** (recorded as open question Q2): make `xpst-auth` the single
store for the profile path and retire `xpst-authflow`'s file store from it, or
teach `xpst-authflow` to read Fernet. Recommendation: the former — `xpst-auth`
already round-trips both directions, and `xpst-authflow`'s Argon2id store has no
Python counterpart to be compatible with.

**Settled and implemented in tranche 1** (Q2, option (a)): `xpst-verify` now
reads through `xpst_auth::credentials::CredentialStore`, and
`crates/xpst-auth/tests/round_trip.rs` pins both directions against a fixture
captured from the real Python store. The `xpst-authflow` store remains in its
crate, off the profile path.

### 2.2 Cooldown / rate-limit ledger: two files, two schemas

| | Python | Rust |
|---|---|---|
| File | `rate_cooldowns.json` (`src/xpst/utils/cooldown_store.py:105`) | `rate_limits.json` (`crates/xpst-limits/src/store.rs:57`) |
| Key | platform (`src/xpst/utils/cooldown_store.py:74`) | `platform\|account` (`crates/xpst-limits/src/store.rs:956`) |
| Fields | `strikes`, `until_iso`, `last_hit_iso`, `last_reason`, `clean_publishes_since_hit` | strikes, deadline, human-stop flag, rolling 24 h instants, per-asset accounts |
| Ladder | 60 s doubling to 24 h (`src/xpst/utils/cooldown_store.py:84`) | the same ladder, ported and pinned (`crates/xpst-limits/src/store.rs:68`; the `tests/python_parity.rs` replay was removed with the parity harness in M0.2, and `tests/store.rs` / `tests/rules.rs` now pin it) |
| Meta family sharing | yes | yes |

The *view* is ported: `crates/xpst-limits/src/cooldowns.rs:60` reads the Python
file read-only and renders the payload `doctor`, `health` and
`xpst_rate_limit_status` serve. The *writer* is not: nothing in the Rust tree
writes `rate_cooldowns.json`.

**Consequence.** A Rust publish that hits a 429 would record the strike in
`rate_limits.json` while the Python engine — still the shipped surface — reads
`rate_cooldowns.json` and sees nothing. During any dual-run window the two engines
would each believe the account is clear. This is the single most dangerous seam in
the port, because the failure mode is "posts twice into a live throttle".

**Decision required** (Q3): during the transition, the Rust engine writes **both**
files — the Python schema as the authoritative one, the Rust ledger as an
additional per-account record — until P6 removes Python. The alternative (Rust
writes only its own) is only safe once Python is gone.

### 2.3 Readback

Python: `PlatformUploader.readback` (`src/xpst/platforms/base.py:792`) with the
default `UNSUPPORTED`, mapped by `src/xpst/services/readback.py:60` into
`verified` / `submitted_unconfirmed` / `not_found`.

Rust: `ReconcileOutcome` (`crates/xpst-pipeline/src/provider.rs:88`) with a
default of `Unknown` — the honest answer for an adapter with no read-only lookup,
and the safe one, because an outcome nobody can verify stays blocked rather than
being retried. Per-provider:

- Bluesky: a real `readback` (`crates/xpst-provider-bluesky/src/provider.rs:423`)
  and `ReadbackState` (`:259`).
- Instagram: `resume_publish` reads the container back before publishing again
  (`crates/xpst-provider-instagram/src/publish.rs:648`).
- YouTube: `ReconcileVerdict` for a lost session
  (`crates/xpst-provider-youtube/src/upload.rs:1039`) — in-flight only.
- X: none.

**Gap.** There is no post-hoc "does this recorded id still exist" readback for
YouTube or X, which is what `xpst delete` and the phone readback need. The
pipeline's `reconcile` default (`Unknown`) is correct but means a YouTube or X
destination that goes unconfirmed stays blocked forever until an adapter supplies
one.

### 2.4 Visibility enforcement

Ported as data and as a decision: `crates/xpst-core/src/visibility.rs:1` is the
registry, `:351` is the refusal sentence, and
`crates/xpst-core/tests/preflight_tables.rs:209` pins the table against a capture
from `src/xpst/visibility.py:53`. The publish-time enforcement is the pipeline's
plan refusal, tested at `crates/xpst-pipeline/tests/pipeline.rs:413`.

**Gap.** The registry is ported; the *uploader-side* enforcement is not, because
no uploader exists. Python enforces twice — in the plan and in the uploader
(`src/xpst/visibility.py:302`) — and the second is what makes "refused with zero
publish attempts" true even if a caller bypasses the plan. A Rust adapter must
carry the same second check.

### 2.5 The anti-bot posting window: not ported at all

Python refuses to publish outside 08:00–23:00 local
(`src/xpst/anti_bot.py:164`) and computes the next opening for a deferral
(`:186`). **There is no Rust equivalent** — a grep for `should_post_now`,
`posting_window` and the hour comparison across `crates/` returns nothing.

**Consequence.** A Rust `post` would publish at 03:00 where Python defers to
08:00. That is a behaviour change in the direction the product explicitly does not
want (it is the mechanism behind "it looks like a bot"), and it is invisible in
any payload comparison because the payload is identical — only the side effect
differs.

This must be ported **before** the first live Rust publish, not after. It is a
pure function of the clock and the local zone, so it is cheap: a `Decision::Defer`
with the next opening, tested against a pinned `TZ`.

---

## 3. The auth flows

Four surfaces need credentials: `auth`, `onboard`, `refresh-tokens`,
`xpst_auth_status`.

### 3.1 What can be ported without a browser

| Flow | Rust today | Portable without a human? |
|---|---|---|
| Read a stored token | `crates/xpst-auth/src/credentials.rs:75` | **yes** — and proven against a Python-written store (§2.1) |
| Refresh an access token | `crates/xpst-authflow/src/flow.rs:285` prepares every field; no POST | **yes** — it is one form POST; no consent screen |
| App password (Bluesky, Mastodon) | `crates/xpst-authflow/src/flow.rs:526` | **yes** — no developer app, no redirect |
| Device code | none (no `device_code` anywhere in `crates/xpst-authflow/src/`) | **yes in principle** — but no device-code flow exists in `xpst-authflow`, and none of the four shipping destinations offers one |
| Token file import | `crates/xpst-auth/src/credentials.rs:150` | **yes** |

### 3.2 What needs a human or a browser

| Flow | Rust today | Why a human |
|---|---|---|
| Google consent (YouTube) | `crates/xpst-authflow/src/flow.rs:367` (loopback listener) | The consent screen is Google's; the operator approves it. **Never automate a Google sign-in** — it violates Google's terms and trips the "unverified app" wall |
| X OAuth 2.0 PKCE | `crates/xpst-authflow/src/flow.rs:444` (headless paste) | X binds each app to a registered callback; the operator pastes the redirect URL back |
| Meta consent (Instagram/Threads/Facebook) | `crates/xpst-authflow/src/platform.rs:29` models the platform; loopback is not registrable with Meta | The operator approves in a browser against a hosted redirect URI |

`crates/xpst-authflow/src/platform.rs:29` carries the support matrix as data —
including the reason for every `No` — so no UI has to guess which shape a platform
can complete.

### 3.3 The Rust equivalent of the Python `connect` wizard

Python's `connect` is a 2,313-line interactive wizard
(`src/xpst/connect.py:2052`) that writes the session file, its encrypted mirror,
the ban-risk acknowledgement **and** flips the platform's `enabled` flag. The Rust
`connect` is ported only for `--guide`, `--dry-run` and the non-TTY
`INTERACTIVE_REQUIRED` refusal (ledger, "Known deviations"); the interactive
executor is a named divergence.

**Recommendation (Q1): do not port the wizard in this tranche.** The Rust
equivalent is the shape `xpst_auth_start` already serves
(`crates/xpst-mcp/src/tools/auth_start.rs`): a plan that names the provider, the
command a human runs, and the docs URL, with `browser_opened: false`. That is
honest, it is already ported, and it keeps the one surface that mutates
`config.yaml` and the credential store in the engine that has been doing it for
years. `auth <platform>` in Rust should print that plan and exit, exactly as
`xpst_auth_start` does, until the wizard is its own card.

What *should* be ported in this tranche is the read half: `auth status` and
`xpst_auth_status` need a live `ProbeSource` (`crates/xpst-auth/src/probe.rs:27`),
which is one identity request per platform — the same read-only smoke
`crates/xpst-verify/src/lib.rs:63` already implements for five platforms
(`crates/xpst-verify/src/platform.rs:29`). That is the cheapest live network call
in the tree and it publishes nothing.

---

## 4. Safety invariants that must survive the port

Each invariant names the Python test that pins it and the Rust test that already
pins the same property (or states that none does).

| # | Invariant | Python test | Rust test | Status |
|---|---|---|---|---|
| 1 | A cooldown **defers**, never drops: `totals.posts_lost == 0` | `tests/test_rate_limit_dry_run.py:84` (and `:60` for the throttle shape) | `crates/xpst-pipeline/tests/pipeline.rs:205` (`a_deferral_is_not_a_failure_and_stays_retryable`), `:742` (`a_rate_limit_defers_and_tells_the_gate`) | **ported** |
| 2 | A visibility refusal publishes **zero** attempts | `tests/test_tiktok_visibility.py:167` (`transport.calls == 0`), `:324` (browser route) | `crates/xpst-pipeline/tests/pipeline.rs:413` (`a_plan_refusal_is_reported_and_never_attempted`); registry pinned by `crates/xpst-core/tests/preflight_tables.rs:209` | **ported at the plan; uploader-side check absent** (§2.4) |
| 3 | `deferred` is **not** `failed` | `tests/test_plan_lifecycle.py:317` | `crates/xpst-pipeline/src/outcome.rs:293` (`PlanState::Deferred`) + `pipeline.rs:205` | **ported** |
| 4 | Per-destination publish is **idempotent** | `tests/test_plan_lifecycle.py:401` (a retry publishes the deferred destination exactly once) | `crates/xpst-pipeline/tests/pipeline.rs:289` (dedupe no-op never counted as a post), `:479` (unconfirmed must be reconciled before retry) | **ported** |
| 5 | Readback is `verified` **only** when the platform answered | `tests/test_plan_lifecycle.py:161` | `crates/xpst-pipeline/src/provider.rs:88` (`ReconcileOutcome::Unknown` default), `crates/xpst-provider-bluesky/src/provider.rs:259` | **ported for Bluesky; absent for YouTube/X** (§2.3) |
| 6 | A limits refusal **short-circuits** the provider | `tests/test_rate_limit_failure_injection.py:116` | `crates/xpst-pipeline/tests/pipeline.rs:358` | **ported** |
| 7 | A damaged ledger **fails closed** and is never reset | `tests/test_rate_limit_hardening_cooldown.py:246` (a restart does not forget the cooldown) | `crates/xpst-limits/tests/store.rs:362` (corrupt state quarantined, fails closed), `crates/xpst-pipeline/tests/durability.rs:551` (damaged plan record) | **ported** |
| 8 | The posting window defers outside 08:00–23:00 | `tests/test_force_now_window_bypass.py:100` | **none** | **absent** (§2.5) |
| 9 | The posting pause refuses an implicit queue write | `tests/test_posting_pause_guard_2026_11_13.py:55` | **none** | **absent** — no Rust schedule deferral exists |
| 10 | `health` and `auth status` cannot disagree about one account | `tests/test_status_surface_agreement.py:376` | **none** | **absent** — both surfaces are stubs |

Invariants 1–7 are the ones the pipeline already carries, and they are the reason
the pipeline is the right foundation rather than a rewrite. Invariants 8–10 are
the ones a port would silently lose, and each is cheap to add.

---

## 5. Ordered tranche plan

Ordered by (a) correctness prerequisites first, (b) surface unlocked per unit of
work, (c) publish risk last. Each tranche is one card.

| # | Tranche | Unlocks | Rationale |
|---|---|---|---|
| 1 | **One credential store** — make `xpst-auth` the profile-path store; retire `xpst-authflow`'s file store from it; fix `xpst-verify`'s read path | 0 surfaces | A correctness prerequisite for every auth and publish command, and a live bug today (§2.1). Small, offline, fully testable. **Done.** |
| 2 | **`health` + `xpst_health`** — the command handler over the blocks that exist, with the missing ones reported as `unavailable` rather than invented | 1 CLI + 1 MCP | Read-only, no publish risk, and it exercises the auth table and the cooldown view end to end. The honest-`unavailable` shape is the same one `doctor` already uses. |
| 3 | **`auth status` + `xpst_auth_status`** — a live `ProbeSource` over `xpst-verify`'s identity requests | 1 CLI + 1 MCP | The first live network read in the Rust engine, and it publishes nothing. Unblocks the `auth` ledger row's network half. |
| 4 | **`post --dry-run`** — plan → confirm → report, no publish | 1 CLI + 1 MCP (dry-run half) | Composes the ported decisions (route plan, visibility, envelopes, ingest verdict) into the pipeline's `plan`/`confirm` (`crates/xpst-pipeline/src/pipeline.rs:281`). Proves the composition root before any adapter exists. |
| 5 | **The publish seam: Bluesky** — a `DestinationPublisher` adapter, the state sink, the journal, the anti-bot window | 1 CLI + 1 MCP (live half) | Bluesky is the reference provider: no browser, no developer app, real readback and delete (`crates/xpst-provider-bluesky/src/provider.rs:423`, `:473`). It is the cheapest way to prove the pipeline↔provider boundary against a real platform. **Done** — `post` and `xpst_post` publish through the pipeline; the window defers or refuses; both cooldown ledgers are written; proven against the scripted fake transport. |
| 6 | **`post` live for YouTube and X** — two more adapters | 1 CLI + 1 MCP | The two providers with the most mature clients (`crates/xpst-provider-youtube/src/upload.rs:1207`, `crates/xpst-provider-x/src/client.rs:285`). Both need the blocking/async boundary handled (`docs/technical/live-transports.md:186`). |
| 7 | **`run` / `watch` / `schedule run` / `backfill` / `failures retry`** — the source half plus the batch commands | 5 CLI + 3 MCP | All eight depend on `post`; the source fetch (`crates/xpst-source/src/lib.rs:1`) is the only new component. |
| 8 | **`delete` + `xpst_delete`** — a per-provider delete contract | 1 CLI + 1 MCP | Needs a delete path for YouTube/X/Instagram (only Bluesky has one) and the id-resolution guard. |
| 9 | **`refresh-tokens`** — the token-endpoint POST | 1 CLI | One form POST over `crates/xpst-authflow/src/flow.rs:285`; low risk, but it rewrites a credential file the operator shares with other lanes, so it comes after the store is unified. |
| 10 | **`serve`** — an `xpst-api` binary plus the scheduler loop | 1 CLI | The router and `serve` exist (`crates/xpst-api/src/app.rs:501`); what is missing is a binary, a loop, and a populated publisher registry. |
| 11 | ~~**`stream fetch-key` / `stream live` / `chat timeline`**~~ | 0 | **Dropped in M0.4**: live-stream relay and chat ingest are not cross-poster concerns, so their Rust half was deleted rather than finished. |
| 12 | ~~**`messenger check-comments` / `messenger_send`**~~ | 0 | **Dropped in M0.4**: the Messenger auto-replier is not a cross-poster, and `crates/xpst-provider-meta` was deleted with it. |
| 13 | **`onboard`** | 1 CLI | A wizard over everything above; last by construction. |

**Stays Python-only until a private live proof exists**: `serve`, `watch`,
`onboard`, `stream *`, `messenger *`. Each either runs unattended (so a divergence
compounds without a human watching) or needs a live account to prove at all.

**The first tranche is #1** — one card, no network, no surface flip, and it fixes
a bug that gets more expensive the longer it sits.

### 5.1 The composition root (a structural decision this design makes)

`xpst-cli` depends on `xpst-mcp` (`crates/xpst-cli/Cargo.toml:41`), so anything
both surfaces need must live **below** `xpst-mcp`. Neither depends on
`xpst-pipeline` today; only `xpst-api` does (`crates/xpst-api/Cargo.toml:21`).
`xpst-publish` depends on the Bluesky, X and YouTube provider crates;
`xpst-provider-instagram` is still an island with no adapter.

So the publish composition cannot live in `xpst-cli` or `xpst-mcp`. Two options:

- **(a) a new crate `xpst-publish`** depending on `xpst-pipeline`, the four
  provider crates, `xpst-state`, `xpst-limits`, `xpst-auth`, `xpst-config` and
  `xpst-media`, with `xpst-cli`, `xpst-mcp` and `xpst-api` all depending on it;
- **(b) `xpst-surface`** (which both already depend on) grows the composition.

**Recommendation: (a).** `xpst-surface` is 19,561 lines of payload builders whose
job is "render the document the Python engine renders"; adding network composition
there would make the one crate that must stay pure the crate that opens sockets.
A dedicated composition root also gives the `DestinationPublisher` adapters a
natural home and keeps `xpst-pipeline` free of provider dependencies (it depends
only on `xpst-core`, `xpst-limits` and `xpst-state`).

---

## 6. Risk register

What could make a Rust adapter silently diverge from Python, and the harness that
would catch each. "Silently" is the operative word: every row below produces a
plausible-looking success or an identical payload with a different side effect.

| # | Risk | Why it bites | Harness that catches it |
|---|---|---|---|
| 1 | **Retry ladder drift** | Python's in-call ladder is `max_retries=3`, `backoff_base=2`, `backoff_max=60.0`, `jitter=0.1` (`src/xpst/utils/retry.py:94`), and the *pacing* ladder is the cooldown store's 60 s doubling to 24 h (`src/xpst/utils/cooldown_store.py:84`). The Rust uploader has its own `backoff` (`crates/xpst-provider-youtube/src/upload.rs:851`) and the limits crate its own ladder (`crates/xpst-limits/src/store.rs:68`). Two ladders means two different request counts for the same fault | A captured fault matrix replayed against both engines, asserting **scheduled delays and call counts**, never wall clock — the shape `tests/test_rate_limit_failure_injection.py:116` already uses |
| 2 | **Error-text truncation** | Python truncates at 600 characters through one helper (`src/xpst/utils/errors.py:442`) and forbids fixed-width slices in adapters (`tests/test_error_truncation_adapters.py:30`). A Rust `&s[..200]` panics on a multi-byte boundary and silently drops the `Retry-After` hint the cooldown machine needs | A byte-compared error corpus per provider, plus a lint-style test that no adapter slices at a fixed width |
| 3 | **JSON key order** | `json.dumps(sort_keys=True)` sorts at every level; `serde_json` renders declaration order. Both parse identically, so a structural comparison passes while the file the other engine reads back differs | Compare **file bytes**, not parsed documents — the rule `crates/xpst-auth/src/credentials.rs:425` and the local-surface harness (removed in M0.2) followed |
| 4 | **Timestamp handling** | Python's `datetime.fromisoformat` accepts any single separator and rejects ordinal dates; naive timestamps are read as UTC. `jiff` and `chrono` differ on ambiguous local times and on `%.f` trimming | A captured parser grid replayed row by row (the shape `xtask/scripts/capture_schedule_time.py` used before the parity harness was removed in M0.2), plus a pinned `TZ` in every scenario |
| 5 | **204 / no-body endpoints** | X's media APPEND returns 204 with no body (`crates/xpst-provider-x/src/client.rs:161`). A generic `expect_success()` that demands a parseable body fails every append live while a fake returning `200 + JSON` keeps the suite green — this exact defect was found and fixed once already (`crates/xpst-provider-x/src/client.rs:30`) | A per-provider registry of no-body endpoints, and a test asserting the fake and the handler agree (`crates/xpst-provider/src/response_shape.rs:138`) |
| 6 | **Unconfirmed folded into failed** | A request written and an answer lost may have published. Folding it into "retryable failure" double-posts; folding it into "could not send" fabricates a fact | `crates/xpst-pipeline/tests/pipeline.rs:479` (reconcile before retry) plus a per-provider lost-answer scenario |
| 7 | **Cooldown ledger split** | §2.2: two files, two schemas. A Rust publish records a strike the Python engine cannot see | A dual-run harness: inject a 429 in Rust, assert the Python `cooldown_report` sees the pause (and the reverse) |
| 8 | **Visibility default** | `--visibility` has no default in Python (`None` = nothing requested, which keeps TikTok's reactive downgrade). A Rust `Option<String>` defaulted to `"public"` is a stricter request that refuses where Python publishes | The captured visibility grid (`crates/xpst-core/tests/preflight_tables.rs:209`) extended with the `None` row |
| 9 | **Posting window** | §2.5: absent. A Rust publish at 03:00 where Python defers to 08:00 produces an identical payload and a different side effect | A clock-injected test at 03:00 and 09:00 local, asserting `Defer` with the next opening |
| 10 | **Idempotency key derivation** | Bluesky derives the record key from content (`crates/xpst-provider-bluesky/src/rkey.rs:45`); YouTube and X get server-side ids. A retry that derives a different key creates a second post | A retry-after-lost-answer scenario per provider asserting exactly one post exists |
| 11 | **Blocking transport in an async executor** | `reqwest::blocking` panics if driven from a runtime; X and Instagram's provider traits are synchronous (`docs/technical/live-transports.md:186`) | The adapter boundary uses `spawn_blocking`; a test that drives the adapter from inside a `tokio` runtime |
| 12 | **Two credential stores** | §2.1: `xpst-authflow` cannot read a Python-written entry, and `xpst-verify` uses it | The round-trip probe in §2.1, promoted to a checked-in test in tranche 1 — `crates/xpst-auth/tests/round_trip.rs`, both directions, against a fixture captured from the real Python store |

---

## 7. Non-goals for the first tranche

Tranche 1 is the credential-store unification. Explicitly **not** in it:

1. **No publish path.** Nothing calls a provider; nothing writes `state.json`.
2. **No live network call.** The store is read and written locally.
3. **No CLI command flipped.** `auth` stays a `stub` ledger row; its local
   branches keep working exactly as they do.
4. **No MCP tool flipped.** The registry's 35/11 split is unchanged.
5. **No new provider crate.** TikTok and Threads stay five-line stubs; the Meta crate was removed in M0.4.
6. **No keychain work.** `XPST_USE_KEYRING` stays a documented divergence.
7. **No Python deletion.** P6 is untouched.
8. **No `xpst-authflow` removal.** Its PKCE, loopback listener, flow matrix and
   ban-risk registry stay; only its *file store* leaves the profile path.
9. **No config-schema change.** `accounts.<platform>` sections are untouched.
10. **No behaviour change to any implemented command.** The 69 implemented rows
    keep their payloads (byte-compared against the Python engine until the parity
    harness was removed in M0.2).

---

## 8. Open questions for the maintainer

None of these blocks the document; each is written with a recommendation so the
work can proceed if the recommendation is accepted.

**Q1 — Does the Rust engine ship its own auth wizard, or delegate to the Python
one during the transition?**
Options: (a) port `connect`'s interactive executor; (b) delegate — Rust `auth
<platform>` prints the plan `xpst_auth_start` already serves and exits.
**Recommendation: (b)**, for this tranche. The wizard mutates `config.yaml`, the
credential store and the ban-risk acknowledgement in one transaction; it is the
last thing that should move, and the delegation shape is already ported and
honest (`browser_opened: false`).

**Q2 — Which credential store wins?**
Options: (a) `xpst-auth` (Fernet, Python-compatible) becomes the profile-path
store and `xpst-authflow`'s file store is retired from it; (b) teach
`xpst-authflow` to read Fernet.
**Recommendation: (a).** `xpst-auth` round-trips both directions today (§2.1);
`xpst-authflow`'s Argon2id store has no Python counterpart to be compatible with,
so keeping it on the profile path means maintaining a second format forever.

**Status: settled as (a), implemented in tranche 1.** `xpst-verify` reads through
`xpst_auth::credentials::CredentialStore`; `xpst-authflow`'s file store is off the
profile path (it stays in the crate for its own tests). Both directions of the
round trip are pinned by `crates/xpst-auth/tests/round_trip.rs` against a fixture
captured from the real Python store
(`xtask/scripts/capture_credential_round_trip.py`, removed with the parity
harness in M0.2 — the fixture is frozen with the Python tree).

**Residual question for the maintainer — do existing Argon2id entries need to
keep working?** Options: (a) no migration — an Argon2id entry is reported as
unreadable and the operator re-authenticates; (b) a one-shot migration that
decrypts Argon2id entries and rewrites them as Fernet.
**Recommendation: (a), for now.** Nothing in the shipped tree writes an Argon2id
entry to a real profile: the only writer is `xpst-authflow`'s own store, and no
CLI, MCP or verify path opens it against `~/.xpst` (the connect flows are still
Python). So the population of affected users is, as far as this tree can tell,
empty — and a migration would have to read `.fallback_secret` as *both* a
passphrase string and raw bytes, which is exactly the ambiguity that made the two
stores incompatible. If a Rust connect path ever writes Argon2id entries before
this is revisited, (b) becomes mandatory and should be its own card.

**Q3 — During the dual-run window, which cooldown file is authoritative?**
Options: (a) Rust writes both (`rate_cooldowns.json` in the Python schema, plus
its own `rate_limits.json`); (b) Rust writes only its own and Python is retired
first.
**Recommendation: (a).** (b) requires P6 before any Rust publish, which inverts
the phase order. (a) costs one extra write and makes the two engines agree.

**Q4 — Which provider is the first live publish?**
Options: (a) Bluesky; (b) YouTube; (c) X.
**Recommendation: (a).** No browser, no developer app, real readback and delete,
and a content-derived record key that makes a retry idempotent by construction.
YouTube and X follow in tranche 6.

---

## Appendix A — re-resolving the evidence

Every `path:line` above was produced by resolving a regex against
`git show c2a6953:<path>`, not typed from memory. To re-check:

```bash
git fetch origin
git show c2a6953:crates/xpst-mcp/src/registry.rs | grep -n 'const ENTRIES'
git show c2a6953:docs/technical/rust-parity-ledger.md | sed -n '7p'
```

The counts in §1.4 come from the ledger table itself:

```bash
git show c2a6953:docs/technical/rust-parity-ledger.md \
  | grep -c '^| `.*` | implemented |'
git show c2a6953:docs/technical/rust-parity-ledger.md \
  | grep -c '^| `.*` | stub |'
```

and from the MCP registry:

```bash
git show c2a6953:crates/xpst-mcp/src/registry.rs | grep -c 'Implementation::Stub'
```

## Appendix B — the baseline this design was measured on

Measured at the base commit `c2a6953`, which is the tree every citation in this
document resolves against — not at `main`, which moves:

```
$ git checkout c2a6953 && cargo test --workspace
result lines: 133  passed: 1257  failed: 0
```

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D
warnings`, `cargo xtask parity` and `cargo xtask ledger` were the other gates that
tree passed (both subcommands were removed with the parity harness in M0.2). A docs-only branch changes none of them; re-run them on whatever
commit you are reading this at rather than quoting the number above.
