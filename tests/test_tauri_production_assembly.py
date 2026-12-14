"""Contracts for the canonical Tauri/Svelte/PyInstaller production assembly."""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]

sys.path.insert(0, str(ROOT))
from scripts.verify_release_version import verify_release_version  # noqa: E402


def _json(path: str) -> dict:
    return json.loads((ROOT / path).read_text(encoding="utf-8"))


def _cargo_package_version() -> str:
    text = (ROOT / "src-tauri" / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r"(?ms)^\[package\].*?^version\s*=\s*\"([^\"]+)\"", text)
    assert match, "Cargo package version is missing"
    return match.group(1)


def _cargo_workspace_version() -> str:
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r"(?ms)^\[workspace\.package\].*?^version\s*=\s*\"([^\"]+)\"", text)
    assert match, "workspace package version is missing"
    return match.group(1)


def test_release_surfaces_are_all_110() -> None:
    pyproject = (ROOT / "pyproject.toml").read_text(encoding="utf-8")
    python_version = re.search(r"(?m)^version\s*=\s*\"([^\"]+)\"", pyproject)
    assert python_version, "Python release version is missing"

    versions = {
        "python": python_version.group(1),
        "cargo": _cargo_package_version(),
        "cargo-workspace": _cargo_workspace_version(),
        "tauri": _json("src-tauri/tauri.conf.json")["version"],
        "ui": _json("ui/package.json")["version"],
        "ui-lock": _json("ui/package-lock.json")["packages"][""]["version"],
    }
    assert versions == {name: "1.3.0" for name in versions}


def _write_release_surface_fixture(root: Path, version: str = "1.3.0", workspace_version: str = "1.3.0") -> None:
    """Smallest tree the release-version gate will read."""
    (root / "src" / "xpst").mkdir(parents=True, exist_ok=True)
    (root / "src-tauri").mkdir(exist_ok=True)
    (root / "ui").mkdir(exist_ok=True)
    (root / "pyproject.toml").write_text(f'[project]\nname = "xpst"\nversion = "{version}"\n', encoding="utf-8")
    (root / "src" / "xpst" / "__init__.py").write_text(f'__version__ = "{version}"\n', encoding="utf-8")
    (root / "src-tauri" / "Cargo.toml").write_text(
        f'[package]\nname = "xpst-shell"\nversion = "{version}"\n', encoding="utf-8"
    )
    (root / "Cargo.toml").write_text(
        f'[workspace]\nmembers = []\n\n[workspace.package]\nversion = "{workspace_version}"\n', encoding="utf-8"
    )
    (root / "src-tauri" / "tauri.conf.json").write_text(json.dumps({"version": version}), encoding="utf-8")
    (root / "ui" / "package.json").write_text(json.dumps({"version": version}), encoding="utf-8")
    (root / "ui" / "package-lock.json").write_text(
        json.dumps({"version": version, "packages": {"": {"version": version}}}), encoding="utf-8"
    )


def test_release_version_gate_covers_the_rust_workspace(tmp_path: Path) -> None:
    """The crate workspace version is a release surface the gate must see.

    Every crate under ``crates/`` inherits ``version.workspace = true``, so a tree
    that bumps pyproject/Tauri/UI but not the root workspace ships a Rust CLI whose
    ``--version`` disagrees with the app it came with.
    """
    _write_release_surface_fixture(tmp_path)
    assert verify_release_version("1.3.0", tmp_path)["cargo-workspace"] == "1.3.0"

    _write_release_surface_fixture(tmp_path, workspace_version="1.2.1")
    with pytest.raises(ValueError) as excinfo:
        verify_release_version("1.3.0", tmp_path)
    assert "cargo-workspace=1.2.1" in str(excinfo.value)


def test_release_version_verification_path_passes() -> None:
    result = subprocess.run(
        [sys.executable, "scripts/verify_release_version.py"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "1.3.0" in result.stdout
    assert "python-runtime" in result.stdout


def test_tauri_builds_ui_and_maps_packaged_resources() -> None:
    config = _json("src-tauri/tauri.conf.json")
    build = config["build"]
    resources = config["bundle"]["resources"]

    # Tauri executes beforeBuildCommand with src-tauri as its working directory.
    assert build["beforeBuildCommand"] == "cd ../ui && npm ci && npm run build"
    assert build["frontendDist"] == "../ui/dist"
    assert resources["../ui/dist"] == "ui"
    assert resources["binaries/engine"] == "binaries/engine"


def test_tauri_workflow_is_deterministic_and_fails_closed() -> None:
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")

    assert "npm ci" in workflow
    assert "npm run build" in workflow
    assert "scripts/build-engine.sh" in workflow
    assert "--onefile" not in workflow
    assert "PyInstaller onefile" not in workflow
    assert "if-no-files-found: error" in workflow
    assert "python scripts/verify_release_version.py" in workflow
    assert "cargo install tauri-cli --version 2.11.4 --locked" in workflow
    assert "cargo tauri build" in workflow
    assert "tauri" in workflow


def test_engine_assembly_is_explicitly_onedir() -> None:
    spec = (ROOT / "build_engine.spec").read_text(encoding="utf-8")
    entry = (ROOT / "scripts" / "engine_entry.py").read_text(encoding="utf-8")

    assert "COLLECT(" in spec
    assert "--onefile" not in spec
    assert "onedir" in entry
    assert "one-file" not in entry


def test_rust_uses_packaged_ui_and_fails_closed_before_spawn() -> None:
    rust = (ROOT / "src-tauri" / "src" / "lib.rs").read_text(encoding="utf-8")

    assert 'let ui_dir = resource_dir.join("ui")' in rust
    assert 'let ui_index = ui_dir.join("index.html")' in rust
    assert "if !engine_exe.is_file() || !ui_index.is_file()" in rust
    assert 'command = command.env("XPST_UI_DIST", ui_dir);' in rust


def test_rust_unix_process_hooks_are_platform_guarded() -> None:
    rust = (ROOT / "src-tauri" / "src" / "lib.rs").read_text(encoding="utf-8")

    assert "#[cfg(unix)]\nfn install_signal_handlers" in rust
    assert "#[cfg(not(unix))]\nfn install_signal_handlers" in rust
    assert "#[cfg(unix)]\nfn acquire_single_instance_lock" in rust
    assert "#[cfg(not(unix))]\nfn acquire_single_instance_lock" in rust
    assert "std::os::unix::io::AsRawFd" not in rust


def test_build_script_writes_the_exact_rust_resource_path() -> None:
    script = (ROOT / "scripts" / "build-engine.sh").read_text(encoding="utf-8")

    assert 'OUT_DIR="$REPO_ROOT/src-tauri/binaries"' in script
    assert '"$OUT_DIR/engine"' in script
    assert 'dist/engine/xpst-engine' in script
    assert "onedir" in script


def test_tauri_workflow_passes_no_empty_apple_identity() -> None:
    """An empty APPLE_SIGNING_IDENTITY is not an absent one.

    The repository has no Apple secrets, so the workflow exported
    APPLE_SIGNING_IDENTITY="" and Tauri ran `codesign --sign ""`, failing every
    bundle with "no identity found" after a successful Rust build.
    """
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")

    assert 'unset "$var"' in workflow
    for variable in ("APPLE_SIGNING_IDENTITY", "APPLE_ID", "APPLE_PASSWORD", "APPLE_TEAM_ID"):
        assert variable in workflow


def test_tauri_workflow_builds_the_installer_without_an_updater_key() -> None:
    """No updater key must not downgrade the bundle set to `app` only.

    The old else-branch built `--bundles app`, so the macOS lane produced no
    .dmg at all and the subsequent upload had nothing to publish. The build is
    now one invocation whose config overlay carries whatever credentials exist.
    """
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")

    assert "--bundles app" not in workflow
    # The configured bundle set is used in the single build invocation.
    assert workflow.count("--bundles ${{ matrix.bundles }}") == 1
    assert 'args=(--target ${{ matrix.target }} --bundles ${{ matrix.bundles }})' in workflow
    # Updater artifacts and Windows signing are both requested through the
    # overlay the step before, never by mutating the committed config.
    assert "steps.overlay.outputs.path" in workflow
    assert '"createUpdaterArtifacts"' in workflow
    assert '"signCommand"' in workflow
    assert "cargo tauri build \"${args[@]}\"" in workflow


def test_tauri_workflow_builds_both_macos_architectures() -> None:
    """darwin-aarch64 and darwin-x86_64 are both real builds.

    The updater manifest has a key per architecture; publishing the arm64
    bundle under the Intel key is the defect this matrix prevents. PyInstaller
    cannot cross-build the engine sidecar, so the Intel leg needs a native
    Intel runner (GitHub retired macos-13; macos-15-intel is the supported
    x86_64 label).
    """
    jobs = _workflow_jobs()
    legs = jobs["build-tauri"]["strategy"]["matrix"]["include"]
    by_target = {leg["target"]: leg for leg in legs}

    assert by_target["aarch64-apple-darwin"]["os"] == "macos-latest"
    assert by_target["x86_64-apple-darwin"]["os"] == "macos-15-intel"
    assert by_target["aarch64-apple-darwin"]["updater_platform"] == "darwin-aarch64"
    assert by_target["x86_64-apple-darwin"]["updater_platform"] == "darwin-x86_64"
    assert by_target["x86_64-pc-windows-msvc"]["updater_platform"] == "windows-x86_64"
    assert by_target["x86_64-unknown-linux-gnu"]["updater_platform"] == "linux-x86_64"
    # The media binary is fetched per architecture, not per runner OS.
    assert by_target["aarch64-apple-darwin"]["media_platform"] == "macos-arm64"
    assert by_target["x86_64-apple-darwin"]["media_platform"] == "macos-x64"


def test_macos_updater_bundle_is_renamed_not_copied() -> None:
    """The release asset set must contain one unambiguously-named macOS archive.

    v1.2.1 copied `xPST.app.tar.gz` to `darwin-aarch64-…` and left the bare name
    in the release; the selector then published that arm64 file as
    darwin-x86_64. A rename leaves no bare name to misattribute.
    """
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")
    step = workflow[workflow.index("Name the macOS updater bundle for its architecture") :]
    step = step[: step.index("- name: Verify app/installer size budget")]

    assert "mv \"$f\"" in step
    assert "cp \"$f\"" not in step
    assert "${{ matrix.updater_platform }}" in step
    # The archive only exists when the overlay asked for updater artifacts, so
    # the step reads that decision instead of assuming it.
    assert "steps.overlay.outputs.updater_artifacts" in step


def _step_run(job: str, marker: str) -> dict:
    for candidate in _workflow_jobs()[job]["steps"]:
        if marker in (candidate.get("name") or ""):
            return candidate
    raise AssertionError(f"no step in {job!r} whose name contains {marker!r}")


def _run_step(run: str, cwd: Path, env: dict[str, str]) -> subprocess.CompletedProcess:
    script = cwd / "step.sh"
    script.write_text(run, encoding="utf-8")
    merged = {"PATH": f"{cwd / 'bin'}:/usr/bin:/bin:/usr/local/bin", "GITHUB_OUTPUT": str(cwd / "github_output")}
    merged.update(env)
    (cwd / "github_output").write_text("", encoding="utf-8")
    return subprocess.run(["bash", str(script)], cwd=cwd, capture_output=True, text=True, env=merged, timeout=120)


def _macos_bundle_dir(root: Path) -> Path:
    path = root / "src-tauri" / "target" / "x86_64-apple-darwin" / "release" / "bundle" / "macos"
    path.mkdir(parents=True, exist_ok=True)
    return path


def test_macos_updater_staging_tolerates_the_no_key_build(tmp_path: Path) -> None:
    """A no-key build cannot produce *.app.tar.gz, so it must not demand one.

    dryrun-tauri-12 (run 44755632565) took the documented no-credentials path -
    it logged `no credentials: building app,dmg with Tauri's default ad-hoc
    signing` and finished both bundles - and then died on the unconditional
    `no *.app.tar.gz` guard. Neither branch of the no-key case could pass, so no
    tag in this repository could produce a release.

    The step is now driven by the overlay's `updater_artifacts` output: `false`
    is a no-op, `true` still fails when the archive is missing (the defect the
    guard exists for), and an unknown value fails closed rather than silently
    dropping the assertion.
    """
    if sys.platform == "win32":
        pytest.skip("the release lanes run this step under bash")

    step = _step_run("build-tauri", "the macOS updater bundle for its architecture")
    assert step["env"]["UPDATER_ARTIFACTS"] == "${{ steps.overlay.outputs.updater_artifacts }}"
    body = step["run"].replace("${{ matrix.updater_platform }}", "darwin-x86_64")

    empty = _macos_bundle_dir(tmp_path)
    proc = _run_step(body, tmp_path, {"UPDATER_ARTIFACTS": "false"})
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert "nothing to stage" in proc.stdout
    assert list(empty.iterdir()) == []

    archives = _macos_bundle_dir(tmp_path)
    for name in ("xPST.app.tar.gz", "xPST.app.tar.gz.sig"):
        (archives / name).write_bytes(b"payload")
    proc = _run_step(body, tmp_path, {"UPDATER_ARTIFACTS": "true"})
    assert proc.returncode == 0, proc.stdout + proc.stderr
    staged = sorted(p.name for p in archives.iterdir())
    assert staged == ["darwin-x86_64-xPST.app.tar.gz", "darwin-x86_64-xPST.app.tar.gz.sig"]


def test_macos_updater_staging_still_fails_when_a_requested_archive_is_missing(tmp_path: Path) -> None:
    """With a signing key the archive is not optional, and an unknown state is fatal."""
    if sys.platform == "win32":
        pytest.skip("the release lanes run this step under bash")

    step = _step_run("build-tauri", "the macOS updater bundle for its architecture")
    body = step["run"].replace("${{ matrix.updater_platform }}", "darwin-x86_64")
    _macos_bundle_dir(tmp_path)

    proc = _run_step(body, tmp_path, {"UPDATER_ARTIFACTS": "true"})
    assert proc.returncode == 1
    assert "requested but not produced" in proc.stdout

    for value in ("", "yes"):
        proc = _run_step(body, tmp_path, {"UPDATER_ARTIFACTS": value})
        assert proc.returncode == 1, value
        assert "expected 'true' or 'false'" in proc.stdout


def test_build_overlay_publishes_whether_updater_artifacts_are_requested(tmp_path: Path) -> None:
    """The staging step's decision must come from the step that decides it.

    The overlay adds `createUpdaterArtifacts` only when TAURI_SIGNING_PRIVATE_KEY
    exists; that same condition is what the staging step consumes, so the two
    cannot disagree.
    """
    if sys.platform == "win32":
        pytest.skip("the release lanes run this step under bash")

    step = _step_run("build-tauri", "Assemble the release build overlay")
    shim_dir = tmp_path / "bin"
    shim_dir.mkdir()
    shim = shim_dir / "python"
    shim.write_text(f'#!/bin/sh\nexec "{sys.executable}" "$@"\n', encoding="utf-8")
    shim.chmod(0o755)

    lookup = tmp_path
    proc = _run_step(step["run"], tmp_path, {"RUNNER_TEMP": str(lookup), "PATH": f"{shim_dir}:/usr/bin:/bin"})
    assert proc.returncode == 0, proc.stdout + proc.stderr
    outputs = (tmp_path / "github_output").read_text(encoding="utf-8")
    assert "updater_artifacts=false" in outputs
    assert "path=" not in outputs
    assert not (tmp_path / "xpst-build-overlay.json").exists()

    keyed = tmp_path / "keyed"
    keyed.mkdir()
    proc = _run_step(step["run"], keyed, {"RUNNER_TEMP": str(keyed), "PATH": f"{shim_dir}:/usr/bin:/bin", "UPDATER_KEY": "secret"})
    assert proc.returncode == 0, proc.stdout + proc.stderr
    outputs = (keyed / "github_output").read_text(encoding="utf-8")
    assert "updater_artifacts=true" in outputs
    assert "path=" in outputs
    assert '"createUpdaterArtifacts": true' in (keyed / "xpst-build-overlay.json").read_text(encoding="utf-8")


def test_updater_flatten_keeps_every_signature_sidecar() -> None:
    """The release lane's Windows and Linux payloads ARE the signed installers.

    `createUpdaterArtifacts: true` reuses the NSIS `.exe`, the `.msi` and the
    Linux `.AppImage`, and signs each in place. The flatten step copied the
    installers but not `.exe.sig` / `.AppImage.sig`, so the manifest job saw
    windows-x86_64 and linux-x86_64 as unsigned while their signatures were in
    the same artifact (dryrun-tauri-4: 2 of 4 platforms publishable).
    """
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")
    step = workflow[workflow.index("Flatten the updater-relevant files") :]
    step = step[: step.index("- name: Select one signed artifact per target")]

    assert "'*.exe.sig'" in step
    assert "'*.AppImage.sig'" in step
    assert "'*.msi.sig'" in step
    assert "'*.app.tar.gz.sig'" in step


def test_an_unsigned_version_tag_is_refused() -> None:
    """Shipping unsigned installers as if signed is the failure this gate stops.

    macOS would trip Gatekeeper and Windows SmartScreen while the release page
    advertises a normal download. The updater `.sig` sidecars are a different
    keypair and do not make an installer code-signed.
    """
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")

    assert "Refuse an unsigned release tag" in workflow
    assert "refusing to publish an unsigned" in workflow
    gate = workflow[workflow.index("Refuse an unsigned release tag") :]
    gate = gate[: gate.index("Import Apple signing cert")]
    assert "APPLE_CERTIFICATE" in gate
    assert "AZURE_CERTIFICATE_PROFILE" in gate
    assert gate.count("if: startsWith(github.ref, 'refs/tags/v')") == 1

    # And the built artifacts are verified, not merely assumed signed.
    assert "Assert macOS signature and notarization" in workflow
    assert "xcrun stapler validate" in workflow
    assert "Assert Windows Authenticode signature" in workflow
    assert "Get-AuthenticodeSignature" in workflow


def test_tauri_workflow_uploads_from_the_target_specific_bundle_dir() -> None:
    """`--target <triple>` writes target/<triple>/release/bundle.

    The literal `src-tauri/target/release/bundle/...` upload and release paths
    matched nothing for a targeted build, so a successful build still failed the
    upload step with if-no-files-found: error.
    """
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")

    assert "src-tauri/target/release/bundle" not in workflow
    assert "src-tauri/target/**/bundle/dmg/*.dmg" in workflow
    assert "src-tauri/target/**/bundle/macos/xPST.app" in workflow


def test_tauri_workflow_asserts_an_installer_exists_and_avoids_gnu_timeout() -> None:
    """The lane must fail loudly when it built no installer, and macOS has no GNU timeout."""
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")

    assert "no .dmg was produced" in workflow
    assert 'timeout 60 "' not in workflow
    assert "if-no-files-found: error" in workflow


def test_tauri_workflow_gates_the_app_and_installer_size_budget() -> None:
    """The size gate measures both the download and the unpacked app.

    Measuring only the installer let 87MB of ffmpeg ride along unnoticed, so the
    unpacked .app now has a hard budget too — and because a bundle that simply
    lost its engine would also be small, the engine sidecar is asserted present
    in the same step.
    """
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")

    assert "Verify app/installer size budget" in workflow
    assert "du -sm \"$APP_PATH\"" in workflow
    assert 'INSTALLER=$(find src-tauri/target -path "$PATTERN" -print -quit)' in workflow

    assert "APP_BUDGET_MB=140" in workflow
    assert "over the ${APP_BUDGET_MB}MB budget" in workflow
    assert "must be resolved at runtime" in workflow
    assert "engine sidecar missing from the app bundle" in workflow
    assert "::error::installer ${SIZE_MB}MB exceeds the ${INSTALLER_BUDGET_MB}MB budget" in workflow


def _workflow_jobs() -> dict:
    import yaml

    return yaml.safe_load((ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8"))["jobs"]


def test_tauri_workflow_publishes_one_asserted_release_asset_set() -> None:
    """One job owns the release, and the published asset set is asserted first.

    Three lanes racing to create the same GitHub release killed a tag build with
    `Creating new GitHub release ... 500 / Too many retries` (dryrun-tauri-1), so
    the lanes upload artifacts and a single publish job collects, asserts,
    checksums and publishes them.
    """
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")
    jobs = _workflow_jobs()

    assert "publish-release" in jobs
    publish = jobs["publish-release"]
    assert publish["needs"] == ["build-tauri"]
    assert publish.get("if") == "startsWith(github.ref, 'refs/tags/')"

    build_lane = workflow.split("publish-release:", 1)[0]
    assert "action-gh-release" not in build_lane, "a build lane still creates the release itself"
    assert "fail_on_unmatched_files: true" in workflow
    assert "would publish no" in workflow, "no platform-coverage assertion before publishing"
    # The action family is the contract; its major is not. Pinning `@v4` here
    # turned every Dependabot major bump into a PR that could never go green,
    # because the bot cannot edit this test. The version lives in the workflow.
    assert re.search(r"upload-artifact@v\d+", build_lane), "build lane does not upload its bundle"
    assert re.search(r"download-artifact@v\d+", workflow), "publish job does not collect the bundles"
    assert "SHA256SUMS" in workflow


def test_tauri_workflow_marks_a_documented_dry_run_tag_as_a_draft() -> None:
    workflow = (ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8")
    assert "dryrun-tauri-*" in workflow
    assert "draft: ${{ !startsWith(github.ref_name, 'v') }}" in workflow
    # A path filter on the tag trigger would be dead config: GitHub does not
    # evaluate path filters for tag pushes, so the lane must not carry one.
    import yaml

    triggers = yaml.safe_load((ROOT / ".github" / "workflows" / "tauri-release.yml").read_text(encoding="utf-8"))[True]
    assert "paths" not in triggers["push"]
    # The archive tag is excluded by a negative pattern, not by `tags-ignore`
    # (GitHub rejects a file that sets both filters on one event). `v*.*.*`
    # alone matches `v1.3.0-python-archive`, so without the exclusion a push of
    # that tag would build and publish desktop installers for a source snapshot.
    assert triggers["push"]["tags"] == ["v*.*.*", "!v*-python-archive", "dryrun-tauri-*"]
    assert "tags-ignore" not in triggers["push"]


def test_release_asset_assertion_runs_and_gates(tmp_path: Path) -> None:
    """The publish job's assertion step is executed, not just grepped for.

    A tag that resolves no installer for a claimed platform must fail before
    anything is published.
    """
    if sys.platform == "win32":
        import pytest

        pytest.skip("the publish job runs on Linux; the step is a bash script")

    step = None
    for candidate in _workflow_jobs()["publish-release"]["steps"]:
        if candidate.get("id") == "assets":
            step = candidate["run"]
    assert step, "publish-release has no asset-resolution step"

    def run(artifacts: dict[str, str]) -> subprocess.CompletedProcess:
        (tmp_path / "release-artifacts").mkdir(exist_ok=True)
        for name, body in artifacts.items():
            path = tmp_path / "release-artifacts" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(body, encoding="utf-8")
        out = tmp_path / "github_output"
        out.write_text("", encoding="utf-8")
        script = tmp_path / "step.sh"
        script.write_text(step, encoding="utf-8")
        return subprocess.run(
            ["bash", str(script)],
            cwd=tmp_path,
            capture_output=True,
            text=True,
            env={"PATH": "/usr/bin:/bin:/usr/local/bin", "GITHUB_REF_NAME": "dryrun-tauri-1", "GITHUB_OUTPUT": str(out)},
            timeout=120,
        )

    complete = {
        "mac/dmg/xPST_1.2.1_aarch64.dmg": "dmg",
        "mac/dmg/media-binaries-PROVENANCE-aarch64-apple-darwin.txt": "prov",
        "win/nsis/xPST_1.2.1_x64-setup.exe": "exe",
        "linux/appimage/xPST_1.2.1_amd64.AppImage": "appimage",
    }
    proc = run(complete)
    assert proc.returncode == 0, proc.stderr
    assert "SHA256SUMS" in (tmp_path / "github_output").read_text(encoding="utf-8")
    assert (tmp_path / "release-artifacts" / "SHA256SUMS").is_file()

    shutil.rmtree(tmp_path / "release-artifacts")
    proc = run({k: v for k, v in complete.items() if not k.startswith("linux")})
    assert proc.returncode == 1
    assert "would publish no Linux installer" in proc.stdout


def test_release_asset_assertion_requires_the_provenance_record(tmp_path: Path) -> None:
    if sys.platform == "win32":
        import pytest

        pytest.skip("the publish job runs on Linux; the step is a bash script")

    jobs = _workflow_jobs()
    step = [s for s in jobs["publish-release"]["steps"] if s.get("id") == "assets"][0]["run"]
    (tmp_path / "release-artifacts").mkdir()
    for name in ("xPST_1.2.1_aarch64.dmg", "xPST_1.2.1_x64-setup.exe", "xPST_1.2.1_amd64.AppImage"):
        (tmp_path / "release-artifacts" / name).write_text("x", encoding="utf-8")
    script = tmp_path / "step.sh"
    script.write_text(step, encoding="utf-8")
    out = tmp_path / "github_output"
    out.write_text("", encoding="utf-8")
    proc = subprocess.run(
        ["bash", str(script)],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        env={"PATH": "/usr/bin:/bin:/usr/local/bin", "GITHUB_REF_NAME": "v1.1.1", "GITHUB_OUTPUT": str(out)},
        timeout=120,
    )
    assert proc.returncode == 1
    assert "would publish no media binary provenance record" in proc.stdout
