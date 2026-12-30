# Dependency advisories: what is fixed, what is ignored, and why

Two gates read advisories, and this note is the long form for both.

The `Licence policy` CI job runs `cargo deny check licenses bans sources
advisories` over **two** lockfiles — the engine workspace (`Cargo.lock`) and the
Tauri shell (`src-tauri/Cargo.lock`). Licences, bans and sources describe policy;
*advisories* describe the world outside the repository, and the world changes on
its own schedule. This note is the long form of every entry in `deny.toml`'s
`[advisories] ignore` list.

The Python half is `pip-audit`, run by the `Vulnerability audit` step of the CI
matrix (`ci.yml`, Python 3.11–3.13), by `Bandit + pip-audit` in
`security-scan.yml`, and by the release gate in `release.yml` and
`scripts/release.sh`. Its ignores are `--ignore-vuln` flags on those commands,
and the section *Python: pip-audit ignores* below is their long form.

The rule that makes the gate mean something: **an ignore is a decision, not a
silence.** Every ignored advisory below names the affected package, why the
advisory does not apply to what this repository builds or why it cannot be
cleared, and the date it was reviewed. `crates/xpst-core/tests/advisory_policy.rs`
fails the build if `deny.toml` and this document stop agreeing, if an ignore
loses its reason, or if `xpst-mcp` enables one of the rmcp transports the
ignores depend on. `tests/test_pip_audit_policy.py` does the same for the
Python side: every `--ignore-vuln` in the workflows and `scripts/release.sh`
must appear in the table below, and every row in that table must still be
ignored somewhere.

## Running it

```bash
cargo install cargo-deny --locked      # or: taiki-e/install-action@cargo-deny
cargo deny check advisories                                    # engine workspace
cargo deny --manifest-path src-tauri/Cargo.toml check advisories   # Tauri shell
cargo deny check licenses bans sources advisories               # what CI runs
```

`deny.toml` sets `[graph] all-features = true`, so the advisory graph prices
every feature combination the workspace *could* build, not just the ones it
does. That is deliberately stricter than the shipped binary and is why an ignore
must argue about the shipped feature set rather than the resolved one.

One consequence to expect and not "fix": the policy file is shared by both
lockfiles, so an ignore that names a shell-only crate reports `no crate matched
advisory criteria` in the engine graph, and vice versa. Those messages are
warnings, the check still exits 0, and they are correct — the ignore simply does
not apply to that graph. If you ever see the reverse (a real advisory with no
ignore), that is a finding, not noise.

## State after the 2026-11-18 pass

Measured, not remembered:

| Lockfile | Before | After |
|----------|--------|-------|
| Engine workspace | 4 vulnerabilities + 3 unmaintained | 0 vulnerabilities + 1 unmaintained |
| Tauri shell | 12 vulnerabilities + 9 unmaintained + 1 yanked crate | 0 vulnerabilities, 4 unmaintained, no yanked crate |

Both now exit 0 on `cargo deny check licenses bans sources advisories`.

Two advisories published after that pass turned both lockfiles red again on
2026-11-23 — RUSTSEC-2026-0592 (`url` 2.5.8) and RUSTSEC-2026-0594 (`cookie`
0.18.2, shell only). Both had upstream patches, so both were cleared by moving
the version (rows in *Cleared by upgrading* below) rather than by adding an
ignore; the counts above hold again.

The last two engine vulnerabilities were the rmcp pair; they cleared when the
MCP SDK moved 0.11.0 → 3.11.0 (see the rmcp row below for what a client sees).

On 2026-12-28 two findings published after the last green run turned both gates
red again, neither caused by a PR's diff: RUSTSEC-2026-0724 (`zbus` 4.4.0 in the
engine lockfile, 5.19.0 in the shell) and the yanked `field-offset` 0.3.6 in the
shell. Both were cleared by moving versions — `zbus` 5.19.0 → 5.19.1 and
`field-offset` 0.3.6 → 0.3.8 in `src-tauri/Cargo.lock`, and `keyring` 3.6.3 →
4.2.0 in the engine, which moves its Linux store from `secret-service` 4.0.0
(`zbus ^4`) to `zbus-secret-service-keyring-store` 1.0.1 (`zbus ^5`, 5.19.1).
The engine's `os-keyring` feature is still OFF by default; the lockfile move is
what clears `cargo audit`, which scans the lockfile regardless of features.

On 2026-12-30 two further advisories published the day before turned both gates
red again, again pre-existing on `main` rather than caused by any PR:
RUSTSEC-2026-0740 (`zbus` 5.19.1 in both lockfiles) and RUSTSEC-2026-0741
(`zvariant` 5.15.1 engine / 5.15.0 shell). Both have fixed releases, so both
were cleared by moving versions — `zbus` 5.19.1 → 5.19.2 (`zbus_macros`
likewise), `zvariant` 5.15.1 → 5.15.2 (engine) and 5.15.0 → 5.15.2 (shell), and
`zvariant_utils` 4.2.0 → 4.2.1, which `zvariant` 5.15.2 requires. No ignore was
added and no source changed.

### Cleared by replacing the crate

An unmaintained notice has no fixed release to move to, so the only way it
leaves this table is by the crate leaving the graph.

| Advisory | Crate | What replaced it |
|----------|-------|------------------|
| RUSTSEC-2026-0555 | `chrono-tz` 0.10.4 | Gone. `xpst-mcp` was its only caller (one IANA-zone lookup for `scheduled_time_local`); it now uses `jiff`, which reads the platform's zoneinfo database and carries a bundled copy for targets without one (Windows). |
| RUSTSEC-2024-0449 | `unsafe-libyaml` 0.2.11 | Gone. It was reachable only through `serde_yaml` 0.9.34+deprecated in `xpst-config` and the crate that is now `xpst-auth::probe`. The maintained forks (`serde_yaml_ng`, `serde_norway`) keep the same c2rust translation under a new name, so the wrapper was replaced instead: the parser is now `serde-saphyr` (safe Rust, no C dependency, `#![forbid(unsafe_code)]`) behind this repository's own `Value`/`Mapping` model in `crates/xpst-config/src/yaml.rs`. |

### Cleared by upgrading

| Advisory | Crate | Fix | What moved |
|----------|-------|-----|------------|
| RUSTSEC-2026-0009 | `time` 0.3.45 | stack exhaustion parsing RFC 2822 input; fixed in 0.3.47 | `time` 0.3.45 → 0.3.55. The ceiling pin `>=0.3.40, <0.3.46` in `crates/xpst-provider-youtube/Cargo.toml` was an MSRV guard for a 1.85 floor that no longer exists; it was blocking the patch. |
| RUSTSEC-2026-0459 | `libsqlite3-sys` 0.38.2 | bundled SQLite before 3.54.0 can return uninitialised page-cache memory for a crafted database + `-wal` pair; fixed in `libsqlite3-sys` 0.39.0 | `rusqlite` 0.40.2 → 0.41.1, `libsqlite3-sys` 0.38.2 → 0.39.1 (bundled SQLite 3.54.1). |
| RUSTSEC-2026-0285, -0346, -0348, -0349 | `rustls` 0.23.43 | TLS 1.3 handshake boundary handling, `Debug` impls exposing session secrets, Brotli decompression allocation, key-share prediction | `rustls` → 0.23.46 |
| RUSTSEC-2026-0382 | `rustls-webpki` 0.103.15 | distrusted emSign intermediates accepted | → 0.103.17 |
| RUSTSEC-2026-0383 | `webpki-root-certs` 1.0.9 | bundled trust anchors include `emSign ECC Root CA - G3` | → 1.0.12 |
| RUSTSEC-2026-0367, -0368, -0369, -0429, -0545, -0548 | `zip` 4.6.1 | SUID/SGID preservation on extract, symlink targets outside the destination, allocation abort on a declared size, unverified AES tags, stream/named-header mismatch | `zip` → 9.7.0, which requires `tauri-plugin-updater` 2.14.1, which requires `tauri` 2.12 |
| RUSTSEC-2025-0075, -0080, -0081, -0098, -0100 | `unic-*` 0.9 | whole `rust-unic` family unmaintained | Gone from the graph: `tauri-utils` 2.10.4 uses `urlpattern` 0.6, which no longer needs `rust-unic` |
| (yanked) | `async-executor` 1.14.0 | yanked release | → 1.14.1 |
| RUSTSEC-2026-0189 | `rmcp` 0.11.0 | DNS rebinding in the Streamable HTTP **server** transport; fixed in 1.4.0 | `rmcp` 0.11.0 → 3.11.0 |
| RUSTSEC-2026-0462 | `rmcp` 0.11.0 | unbounded response buffering in the Streamable HTTP **clients**; fixed in 3.9.0 | same move |
| RUSTSEC-2026-0592 | `url` 2.5.8 | `Url::origin()` recursed into nested `blob:` URLs with no depth limit, so a crafted URL aborts the process with a stack overflow that `catch_unwind()` cannot catch; fixed in 2.5.9 | `url` 2.5.8 → 2.5.9 in **both** lockfiles, which requires `form_urlencoded` 1.2.2 → 1.2.3 (`url` 2.5.9 declares `^1.2.3`). |
| RUSTSEC-2026-0594 | `cookie` 0.18.2 | private-cookie AEAD nonces can repeat across a `fork()`: the nonce counter is copied into each child, so two processes can encrypt under the same key/nonce pair; fixed in 0.18.3 | `cookie` 0.18.2 → 0.18.3 in `src-tauri/Cargo.lock`. It is reached only through `tauri` 2.12.7 — the shell has no direct `cookie` dependency and no `PrivateJar`/`cookie::` reference in `src-tauri/src/`, so the affected `PrivateJar::add`/`add_original` were never called here. The patch exists, so the version moved instead of an ignore being argued. |
| RUSTSEC-2026-0724 | `zbus` 4.4.0 (engine) and 5.19.0 (shell) | a message header with an unknown field code stops the connection reading, cutting a program off from D-Bus (denial of service); fixed in 5.19.1 and 6.9.0 | Shell: `zbus` 5.19.0 → 5.19.1 (`zbus_macros` 5.19.0 → 5.19.1) in `src-tauri/Cargo.lock`, reached via `tauri-plugin-single-instance` 2.5.5 → `zbus ^5.9`. Engine: `keyring` 3.6.3 → 4.2.0 (`default-features = false`, `features = ["v1"]`), which replaces `secret-service` 4.0.0 (`zbus ^4`) with `zbus-secret-service-keyring-store` 1.0.1 → `secret-service` 5.2.0 → `zbus` 5.19.1. `keyring` 4.x keeps the `Entry::new`/`get_password`/`set_password`/`delete_credential`/`Error::NoEntry` surface `flow::keychain` uses, so no code change was needed; the Linux store is pure Rust (no `libdbus-sys`), and the `os-keyring` feature stays OFF by default. |
| (yanked) | `field-offset` 0.3.6 | yanked release | → 0.3.8 in `src-tauri/Cargo.lock` (reached via `muda` → Tauri plugins; 0.3.8 drops the `rustc_version` build dependency). |
| RUSTSEC-2026-0740 | `zbus` 5.19.1 (both lockfiles) | one message from any peer can cut a program off from D-Bus, use up to 3 GiB of memory, or panic on a structure-to-larger-type conversion; fixed in 5.19.2 and 6.10.0 | `zbus` 5.19.1 → 5.19.2 and `zbus_macros` 5.19.1 → 5.19.2 in **both** lockfiles. Reached in the engine through the optional `os-keyring` feature (`keyring` 4.2 → `zbus-secret-service-keyring-store` 1.0.1 → `secret-service` 5.2.0 → `zbus ^5`) and in the shell through `tauri-plugin-single-instance` 2.5.5 (`zbus ^5.9`). |
| RUSTSEC-2026-0741 | `zvariant` 5.15.1 (engine), 5.15.0 (shell) | untrusted data can use up memory (each container in a deserialized `Value` copied its own signature) or panic on some conversions; fixed in 5.15.2 | `zvariant` 5.15.1 → 5.15.2 (engine) and 5.15.0 → 5.15.2 (shell), with `zvariant_utils` 4.2.0 → 4.2.1, which `zvariant` 5.15.2 declares. The advisory notes that programs using `zvariant` through `zbus` 5 get the fixes with `zbus` 5.19.2; the lockfile moves both. |

The shell movement is one change: `tauri` 2.11.5 → 2.12.7 with its first-party
plugins (`tauri-plugin-updater` 2.14.1, `tauri-plugin-single-instance` 2.5.5,
`tauri-plugin-dialog`, `-shell`, `-deep-link`). Its 11 unit tests pass on the new
stack, and `rust-version` moved 1.77 → 1.90 because the new plugins declare 1.90.

### Ignored, with reasons

Five entries remain, and none of them is a vulnerability: every one is an
unmaintained-crate notice, and none has a release that would remove it today.
The `zbus` 5 chain is now in both lockfiles — the shell through
`tauri-plugin-single-instance`, the engine through the optional `os-keyring`
feature (`keyring` 4.2's `v1` store) — and the GTK3 proc-macro is shell-only.
The engine's other surviving ignore is `chrono`.

| Advisory | Crate | Kind | Why it cannot bite | Removal trigger |
|----------|-------|------|--------------------|-----------------|
| RUSTSEC-2026-0543 | `chrono` 0.4.45 | unmaintained (all versions) | Unmaintained ≠ vulnerable; there is no fixed release. This workspace no longer calls it — the three direct uses (rendering `scheduled_time_local`, parsing rate-limit cooldown timestamps, credential expiry checks) were replaced with `jiff` — so what remains is a third-party edge: `atrium-api` (Bluesky record timestamps), `schemars` and `rmcp`. No `chrono` type appears in an API of ours, and the advisory DB's concern is maintenance rather than a reachable defect. | `atrium-api`, `rmcp` or `schemars` dropping it |
| RUSTSEC-2024-0370 | `proc-macro-error` 1.0.4 | unmaintained | Proc-macro dependency of `glib-macros`/`gtk3-macros` (Tauri's GTK3 stack): it executes at **compile time** and is not linked into the shipped binary. | gtk-rs beyond 0.18 upstream in Tauri |
| RUSTSEC-2026-0370 | `zvariant` 5.15.2 (both lockfiles) | unmaintained | Merged into `zbus` 6, but `tauri-plugin-single-instance` 2.5.5 — the newest 2.x — pins `zbus ^5.9`, and `keyring` 4.2's `v1` store (`zbus-secret-service-keyring-store` 1.0.1) pins `zbus ^5`. No vulnerable code, only a maintenance statement. | `tauri-plugin-single-instance` 3.x and a keyring store on `zbus` 6 |
| RUSTSEC-2026-0371 | `zbus_names` 4.3.5 (engine), 4.3.4 (shell) | unmaintained | Same `zbus` 5 chain, same upstream pins. | Same |
| RUSTSEC-2026-0372 | `zvariant_derive` 5.15.1 (engine), 5.15.0 (shell) | unmaintained | Same chain; a derive macro, compile time only. | Same |

Both halves of that follow-up are done. The MCP SDK move below cleared the two
rmcp advisories, and replacing `chrono`/`chrono-tz` and `serde_yaml` cleared the
other two — the ignore list therefore carries no vulnerability, and the engine's
one survivor is `chrono`, reached only by third-party code.

## Python: pip-audit ignores

`pip-audit` audits the **installed** dependency set against PyPI advisories. It
runs in four places, and all four carry the same ignore list:

| Where | Command |
|-------|---------|
| `ci.yml` → `test` → `Vulnerability audit` (Python 3.11–3.13; 3.10 skips by design) | `pip-audit --ignore-vuln CVE-2026-137940` |
| `security-scan.yml` → `Bandit + pip-audit` | `python -m pip_audit --skip-editable --progress-spinner off --ignore-vuln CVE-2026-137940` |
| `release.yml` → `build-python` → `Release gate` | `pip-audit --ignore-vuln CVE-2026-137940` |
| `scripts/release.sh` | `pip-audit --ignore-vuln CVE-2026-137940` |

`tests/test_pip_audit_policy.py` fails if any of those commands drops the flag,
if a flag names an id that is not in the table below, or if a row below is no
longer ignored anywhere.

| Advisory | Package | Kind | Why it cannot bite | Removal trigger |
|----------|---------|------|--------------------|-----------------|
| CVE-2026-137940 (GHSA-rr9w-vmjp-9cg9) | `pillow` 13.0.0 | vulnerability, **no fixed release** | Published 2026-12-22; `last_affected: 13.0.0` and PyPI's newest pillow is 13.0.0 (measured 2026-12-23), so there is no version to move to. The defect is in `ImageMath`'s integer divide/modulo macros (`DIV_I`/`MOD_I`): `INT32_MIN / -1` and `INT32_MIN % -1` overflow and raise SIGFPE on a mode-`I` image from a crafted TIFF (CWE-190, CVSS 4.0 `AV:L/AC:H/AT:P/PR:N/UI:P/VC:N/VI:N/VA:H`). pillow reaches xPST only as a transitive of `instagrapi` and `fastembed`; nothing in `src/` or `scripts/` imports `PIL` (`tests/test_dependency_reality.py` pins that), and neither `instagrapi` 3.2.26 nor `fastembed` 0.10.0 calls `ImageMath` (measured by scanning both wheels) — instagrapi only uses `Image.open`/`resize`/`thumbnail`/`save`. Pinning pillow below 13.0.0 is not an option: 12.3.0 carries 43 advisories that 13.0.0 fixed, including this one. | A pillow release newer than 13.0.0 is published (or the advisory gains a fixed version): bump the resolved pillow, delete the flag from the four commands above and this row, and re-run `pip-audit` on 3.11–3.13. Re-argue the ignore if xPST ever imports `PIL` or `ImageMath` directly. |

Reviewed 2026-12-23. Note that `uv.lock` still pins pillow 12.3.0 (instagrapi
3.1.0 / fastembed 0.9.1) while CI installs with pip and resolves 13.0.0; the
lockfile is not what `pip-audit` measures, and moving it is a dependency bump of
its own.

## The MCP SDK move (rmcp 0.11.0 → 3.11.0)

The two rmcp advisories were the only vulnerabilities that list ever carried. They
were cleared by moving the SDK rather than by re-arguing the feature set: the
server-transport fix is 1.4.0 and the client-transport fix is 3.9.0, so 3.11.0 is
the current line that carries both. `xpst-mcp` still enables only `server` +
`transport-io` — nothing in this move turns an HTTP transport on.

What a client sees is asserted, not assumed.
`crates/xpst-mcp/tests/stdio_smoke.rs` drives the real binary and pins the
negotiation matrix:

| Client asks for | Server negotiates | Why |
|---|---|---|
| 2024-11-05 | 2024-11-05 | echoed |
| 2025-03-26 | 2025-03-26 | echoed |
| 2025-06-18 | 2025-06-18 | echoed — 0.11.0 downgraded these clients to 2025-03-26 |
| 2025-11-25 | 2025-11-25 | echoed |
| 2026-07-28 | 2025-11-25 | that revision has no `initialize` handshake, so a client that opens with the handshake is served the newest handshake revision instead |

A client that speaks *only* the 2026-07-28 generation never sends `initialize` —
it puts the version in each request's `_meta` — and that request is refused with
`-32022 Unsupported protocol version` naming the four revisions above. That
refusal is deliberate rather than incidental: this server would have to serve a
lifecycle nothing here tests, and 0.11.0 did worse than refuse — it answered
nothing at all, leaving the client to time out.

The declared set is `xpst_mcp::SUPPORTED_PROTOCOL_VERSIONS`: the four
`initialize`-handshake generations, stated explicitly so a later SDK bump cannot
silently widen what this server claims to speak. Apart from the negotiated
`protocolVersion` — the one field the table above moves — nothing else on the
wire changed: the 47 `tools/list` schemas, the consent refusals and the tool
result shape (`isError` + `content[0].text`) are byte-identical under every
negotiated version, and a capture diffed path by path across all five requested
versions differed in exactly three paths, all of them `protocolVersion`.

## Why the toolchain floor moved

`rust-version` is a promise about what builds this tree, and the previous value
was already false before any of this work:

```
$ cargo +1.85.0 check --workspace --all-targets
error: rustc 1.85.0 is not supported by the following packages:
  encoding_rs@0.8.44 requires rustc 1.88
  uuid@1.29.3 requires rustc 1.89.0
```

The engine workspace now declares `rust-version = "1.89"`, which is both the
lowest floor the committed graph actually builds on and the lowest floor that
admits the patched `time` and `rusqlite` releases. It is verified, not asserted:

```bash
cargo +1.89.0 check --workspace --all-targets
```

The caps that pinned `idna_adapter` and the `icu_*` family were MSRV guards for
the 1.85 floor; with the floor gone they only guaranteed stale Unicode data, so
they were removed rather than re-pointed.

`cargo-deny` itself is not a dependency of this project: CI installs it with
`taiki-e/install-action@cargo-deny` (currently 0.21.0). Local runs need
`cargo install cargo-deny --locked`.

## Reviewing this again

Re-run both commands above when: the Rust engine job adds or drops a dependency
family, a Tauri plugin moves a major version, or six months pass. An ignore whose
`Removal trigger` has fired is a bug, not a stale comment — clear it in the same
PR that moves the dependency.
