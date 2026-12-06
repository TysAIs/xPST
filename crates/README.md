# Rust engine workspace (P0 scaffold)

This workspace is phase **P0** of [the Rust rebuild proposal](../docs/PROPOSAL-RUST-REBUILD.md):
the crate layout, the full CLI command tree, read-only config/state paths, and the CI
gates. It is deliberately cheap and reversible — it proves the toolchain before any
behaviour moves.

**Nothing here is the shipped surface yet.** The Python engine in `../src/` still runs
every post, and the published `xpst` on this machine is still the Python install. This
workspace builds a second binary, `target/release/xpst`, which answers read-only
questions and refuses everything else with
`not implemented in the Rust engine yet`.

## What actually works

| Command | Behaviour |
|---|---|
| `xpst config show` | Reads `~/.xpst/config.yaml` and prints it, secrets masked. Byte-identical to the Python engine's output, including `json.dumps` separators and the masking rule. `--raw` is the only way a secret reaches stdout. |
| `xpst config validate` | Read-only validation. Reports `{"valid", "checks"}`; exits `2` when a blocker is found. Old-but-supported schemas are reported as *migration pending*, not as errors — P0 has no write path to migrate with. |
| `xpst doctor` | The live health report: canonical per-provider status with badge truth, per-role posting verdicts, quota rows, ban-risk advisories, rate-limit cooldowns and the environment checklist. Byte-identical to the Python engine on a profile with no credentials; a provider that holds a credential is reported `unverified` until the live transports land. |
| `xpst version`, `xpst --version` | What this binary is. `--version` matches Click's `xPST, version <v>` shape. |
| `xpst status` | The statistics payload the Python engine prints, field for field, from a read-only state load. Creates the first-run `config.yaml` the way Python does when the profile is new. |
| `xpst schedule list` | The queue with each entry's local rendering, plus the pause marker and any `schedule.json.paused-*` snapshots, so an empty list cannot read as "paused and emptied". |
| `xpst failures list` | The dead-letter queue: status (`open`/`resolved`), age, count and the platform's error. |
| `xpst auth status` | The live authentication report: the credential store's keys, the canonical per-provider table with its truthful badge, quota remaining and the forward-looking credential watchdog. The verdicts come from one read-only identity request per platform (no retries, no token refresh); a disabled provider that still holds a credential is probed read-only and reported in the watchdog's `disabled_but_dead` bucket. |

Everything else — 10 of the 88 leaf commands — parses its arguments exactly as the
Python CLI does and then exits `1` with the message above. Argument errors (missing
required option, unknown flag) are exit `2`, matching Click. The 14 group containers
(`analytics`, `byo`, `chat`, `config`, `failures`, `generate`, `kb`, `mcp`, `media`,
`messenger`, `plugins`, `schedule`, `state`, `stream`) print help in both engines.

`docs/technical/rust-parity-ledger.md` is the per-command answer to "is this one
implemented, which crate owns it, and does the Python path it replaces call the
network". It is generated from the engine's own tables by `cargo xtask ledger
--write`, and `cargo test -p xpst-cli` fails when it drifts.

`docs/technical/cli-parity-gates.md` is the companion map for the stubs: why each
remaining command is not a mechanical port (network, the dashboard server, the vector
store, or a named blocker), with the deciding `src/xpst/` call cited for every one.

Read-only is a hard property for the read paths: they open files for reading only,
never upload and never open a socket. The one write is `status`'s first-run config
materialization, which mirrors `XPSTConfig.load` on a profile that has no config
yet.

## Non-goals in P0

* No writes to `state.json` or `schedule.json` on the read paths. The exceptions are
  the first-run `config.yaml` that `status` materializes exactly as the Python loader
  does on a profile that has none, and the live `post` path (tranche 5), which writes
  `state.json`, the plan journal, the schedule store (a deferral) and both cooldown
  ledgers — through the crates that own them, never by hand.
* No posting on the read paths. `post --dry-run` plans and writes nothing; `post`
  without `--dry-run` publishes through the pipeline, and its only adapter is Bluesky,
  proven against the scripted fake transport (no test opens a socket).
* No migrations applied — only detected, and only in memory.
* `src-tauri/` is untouched and is **not** a workspace member; `xpst-app` is an empty
  placeholder until P4+ folds the shell in.

## Crates

`crates/` mirrors the crate map in the proposal. Most crates are empty-but-compiling
placeholders: no behaviour is declared in a crate until the phase that owns it lands a
test for it. `xtask` is the only place a Python interpreter is invoked, and only for
developer tooling — the shipped binary has no Python runtime dependency.

```
crates/xpst-cli      command tree, exit-code contract, P0 read-only commands
crates/xpst-config   config read path: YAML, masking, validation, typed account sections
crates/xpst-state    state.json v2 + schedule read path
crates/xpst-media    ffmpeg/ffprobe discovery (no execution)
crates/xpst-jobs     the unified publish job: request validation, state machine, daily caps, ledger
xtask                parity capture/diff and release-binary size report
```

## Working on it

```bash
cargo test --workspace                 # unit + parity + read-path + contract tests
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo audit
cargo xtask ledger                     # the parity ledger is current
cargo xtask size                       # build release and report the binary size
```

The local-surface parity test replays fixtures captured from the Python engine.
To compare the two engines live instead (needs a Python that can import
`xpst.cli`):

```bash
PYTHONPATH=src XPST_PYTHON=<venv>/bin/python python xtask/scripts/capture_local_surface.py \
  --check-with target/debug/xpst
```

The CI job `rust` in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) runs the
same commands. It sits alongside the Python matrix, which is unchanged.

## Command-tree parity

`crates/xpst-cli/src/parity/cli_parity.json` is generated from the Python engine's Click
tree and is the contract for the CLI surface. It records every command path, every flag
and alias, the help text and the provenance (repo, commit, source file).

* `cargo test -p xpst-cli --test parity` fails if the Rust tree is missing a command
  path or a flag, if a parent's `--help` no longer lists a child, or if a command was
  invented that the Python CLI does not have.
* `cargo xtask parity` re-captures the manifest and diffs it against the checked-in
  copy, so a new command in `src/xpst/cli.py` cannot go unnoticed. `--write` updates it;
  review the diff like any other contract change.
* CI runs the same comparison (`xtask/scripts/capture_python_cli.py` + `diff`).

To capture, the script needs the Python engine importable (`pip install -e .` in the
repo root, or `PYTHONPATH=src` inside a venv that has its dependencies).

`crates/xpst-cli/tests/fixtures/config-sample.*` are generated goldens: the masked and
raw JSON are produced by the Python engine itself
(`xtask/scripts/generate_config_goldens.py`), not hand-written, so the Rust read path is
diffed against the real implementation rather than against a guess.

## Posting is paused

`docs/DIRECTION.md` D-7 keeps the posting pause and the rate-limit safety stack in force
during the rebuild. P0 inherits that for free: it cannot post. A missing
`~/.xpst/schedule.json` is reported as "no scheduled posts (paused or unused)", not as a
fault.
