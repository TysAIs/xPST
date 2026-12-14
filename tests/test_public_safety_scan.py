"""Public repository safety scan tests.

Fixture values are assembled from fragments so the test file itself stays clean
when the scanner (or this same test module) is scanned in CI.
"""

from __future__ import annotations

import json
import subprocess
import tarfile
import zipfile
from typing import TYPE_CHECKING

from scripts import scan_public_safety as scanner
from scripts.scan_public_safety import (
    scan_artifact,
    scan_history,
    scan_public_safety,
)

if TYPE_CHECKING:  # pragma: no cover - typing only
    from pathlib import Path

# --- Synthetic fixture fragments (never stored as whole values) -----------
FAKE_USER = "j" + "doe"
MAC_HOME = "/Users/" + FAKE_USER
LINUX_HOME = "/home/" + FAKE_USER
WIN_HOME = "C:" + "\\" + "Users" + "\\" + FAKE_USER
FAKE_EMAIL = "jane.doe" + "@" + "gmail" + "." + "com"
FAKE_PHONE = "+1 415" + "-555" + "-0142"
PRIVATE_KEY_HEADER = "-----BEGIN " + "RSA PRIVATE KEY" + "-----"
HOSTNAME = FAKE_USER + "-macbook-pro" + ".local"
USER_ENV = "USER=" + FAKE_USER + "123"
SERVICE_ACCOUNT_JSON = '{"type":' + ' "service_account", "private_key_id": "abc"}'
GITHUB_TOKEN = "ghp_" + ("A" * 40)
AWS_ACCESS_KEY = "AKIA" + ("A1" * 8)
AWS_SECRET_VALUE = "s" * 40
GOOGLE_API_KEY = "AIza" + ("b" * 35)
GENERIC_TOKEN = "glpat-" + ("c" * 24)


# --- Existing behaviour ---------------------------------------------------
def test_public_safety_scan_flags_sensitive_filename(tmp_path):
    secret_file = tmp_path / "x_cookies.json"
    secret_file.write_text("{}", encoding="utf-8")

    result = scan_public_safety(tmp_path, [secret_file])

    assert result["ok"] is False
    assert result["findings"][0]["kind"] == "sensitive_file"


def test_public_safety_scan_flags_high_confidence_token(tmp_path):
    source = tmp_path / "example.py"
    source.write_text('TOKEN = "' + GITHUB_TOKEN + '"\n', encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert result["ok"] is False
    assert result["findings"][0]["kind"] == "github_token"


def test_public_safety_scan_allows_documentation_words(tmp_path):
    doc = tmp_path / "README.md"
    doc.write_text("Do not commit tokens, cookies, sessions, or API keys.\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [doc])

    assert result["ok"] is True
    assert result["findings"] == []


# --- Absolute home paths --------------------------------------------------
def test_flags_macos_home_path(tmp_path):
    source = tmp_path / "build.sh"
    source.write_text('clang -o app "' + MAC_HOME + '/proj/build/app"\n', encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["home_path_macos"]


def test_flags_macos_home_path_in_file_url(tmp_path):
    meta = tmp_path / "direct_url.json"
    meta.write_text('{"url": "file://' + MAC_HOME + '/xPST"}', encoding="utf-8")

    result = scan_public_safety(tmp_path, [meta])

    assert [f["kind"] for f in result["findings"]] == ["home_path_macos"]


def test_flags_linux_home_path(tmp_path):
    source = tmp_path / "deploy.sh"
    source.write_text("cp " + LINUX_HOME + "/app /srv/app\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["home_path_linux"]


def test_flags_windows_home_path(tmp_path):
    source = tmp_path / "notes.txt"
    source.write_text("built in " + WIN_HOME + "\\src\\app\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["home_path_windows"]


def test_allows_placeholder_home_paths(tmp_path):
    doc = tmp_path / "INSTALL.md"
    doc.write_text(
        "Use /Users/<user>/xPST, /home/xpst/app, /home/user/app "
        "and C:\\Users\\tester\\AppData\n",
        encoding="utf-8",
    )

    result = scan_public_safety(tmp_path, [doc])

    assert result["ok"] is True, result["findings"]


# --- Personal email -------------------------------------------------------
def test_flags_personal_email(tmp_path):
    doc = tmp_path / "CONTACT.md"
    doc.write_text("Reach the maintainer at " + FAKE_EMAIL + ".\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [doc])

    assert [f["kind"] for f in result["findings"]] == ["personal_email"]


def test_allows_noreply_and_project_emails(tmp_path):
    doc = tmp_path / "CONTRIBUTING.md"
    doc.write_text(
        "Co-authored-by: dev 12345+dev@" + "users.noreply.github.com\n"
        "Contact: help@" + "example.com\n",
        encoding="utf-8",
    )

    result = scan_public_safety(tmp_path, [doc])

    assert result["ok"] is True, result["findings"]


def test_allows_documentation_placeholder_email(tmp_path):
    doc = tmp_path / "setup-youtube.md"
    doc.write_text("Send it to your" + ".email@" + "gmail.com\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [doc])

    assert result["ok"] is True, result["findings"]


def test_allows_reserved_test_domain_email(tmp_path):
    doc = tmp_path / "test_ssrf_guard.py"
    payload = "https://user:" + "pw@" + "example.test/x"
    doc.write_text('validate("' + payload + '")\n', encoding="utf-8")

    result = scan_public_safety(tmp_path, [doc])

    assert result["ok"] is True, result["findings"]


def test_allows_synthetic_user_assignment(tmp_path):
    source = tmp_path / "conftest.py"
    source.write_text('USERNAME = "' + "synthetic" + '-admin"\n', encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert result["ok"] is True, result["findings"]


def test_email_like_asset_path_is_not_flagged(tmp_path):
    conf = tmp_path / "tauri.conf.json"
    conf.write_text('{"icon": "icons/128' + "x128@2x" + '.png"}\n', encoding="utf-8")

    result = scan_public_safety(tmp_path, [conf])

    assert result["ok"] is True, result["findings"]


def test_single_char_email_in_binary_strings_is_not_flagged(tmp_path):
    blob = tmp_path / "font.dat"
    blob.write_bytes(b"\x00\x01" + b"g@" + b"a.co" + b"\x00\x02")

    result = scan_public_safety(tmp_path, [blob])

    assert result["ok"] is True, result["findings"]


# --- Phone numbers --------------------------------------------------------
def test_flags_phone_number(tmp_path):
    doc = tmp_path / "CONTACT.md"
    doc.write_text("Call " + FAKE_PHONE + " for support.\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [doc])

    assert [f["kind"] for f in result["findings"]] == ["phone_number"]


def test_ignores_dates_versions_and_long_digit_runs(tmp_path):
    doc = tmp_path / "CHANGELOG.md"
    doc.write_text(
        "Released 2026-09-14 build 1234567890123456789 hash 0123456789abcdef0123456789\n",
        encoding="utf-8",
    )

    result = scan_public_safety(tmp_path, [doc])

    assert result["ok"] is True, result["findings"]


# --- Credential shapes ----------------------------------------------------
def test_flags_private_key(tmp_path):
    source = tmp_path / "key.txt"
    source.write_text(PRIVATE_KEY_HEADER + "\nMIIE\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["private_key"]


def test_flags_aws_access_key(tmp_path):
    source = tmp_path / "cfg.py"
    source.write_text('KEY = "' + AWS_ACCESS_KEY + '"\n', encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["aws_access_key"]


def test_flags_aws_secret_key(tmp_path):
    source = tmp_path / "cfg.ini"
    source.write_text("aws_secret_access_key = " + AWS_SECRET_VALUE + "\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["aws_secret_key"]


def test_flags_gcp_service_account(tmp_path):
    source = tmp_path / "sa.json"
    source.write_text(SERVICE_ACCOUNT_JSON + "\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["gcp_service_account"]


def test_flags_google_api_key(tmp_path):
    source = tmp_path / "cfg.py"
    source.write_text('GOOGLE = "' + GOOGLE_API_KEY + '"\n', encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["google_api_key"]


def test_flags_generic_api_token(tmp_path):
    source = tmp_path / "cfg.py"
    source.write_text('TOKEN = "' + GENERIC_TOKEN + '"\n', encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["api_token"]


# --- Machine / user names -------------------------------------------------
def test_flags_hostname_assignment(tmp_path):
    source = tmp_path / "cfg.env"
    source.write_text("hostname=" + HOSTNAME + "\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["machine_name"]


def test_ignores_local_attribute_access(tmp_path):
    source = tmp_path / "code.py"
    source.write_text("value = self.config.local\nother = data.sources.local\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert result["ok"] is True, result["findings"]


def test_flags_uppercase_user_env_assignment(tmp_path):
    source = tmp_path / "run.sh"
    source.write_text(USER_ENV + "\nexport HOME_PREFIX=/x\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["user_name"]


def test_ignores_lowercase_username_config_field(tmp_path):
    source = tmp_path / "config.py"
    source.write_text("username = self.account.name\nusername: str = 'testuser'\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert result["ok"] is True, result["findings"]


def test_denylist_env_flags_configured_identifier(tmp_path, monkeypatch):
    monkeypatch.setenv("XPST_PUBLIC_SAFETY_DENYLIST", "zzqq" + "-personal-token")
    source = tmp_path / "notes.md"
    source.write_text("machine zzqq" + "-personal-token is used for builds\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["user_name"]


# --- Checked-in deny list (D-2 enforcement) -------------------------------
# Tokens are assembled from fragments so this module stays clean when it is
# itself scanned, exactly like the fixture values above.
DENY_FILE = ".public-safety-denylist"


def _write_denylist(root, text):
    (root / DENY_FILE).write_text(text, encoding="utf-8")


def test_denylist_file_flags_configured_identifier(tmp_path):
    token = "zzqq" + "-file-token"
    _write_denylist(tmp_path, f"# checked-in list\n\n{token}\n")
    source = tmp_path / "notes.md"
    source.write_text(f"builds run on {token}\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["user_name"]
    assert token not in json.dumps(result)


def test_denylist_env_unions_with_checked_in_file(tmp_path, monkeypatch):
    file_token = "zzqq" + "-file-token"
    env_token = "zzqq" + "-env-token"
    _write_denylist(tmp_path, f"{file_token}\n")
    monkeypatch.setenv("XPST_PUBLIC_SAFETY_DENYLIST", env_token)
    source = tmp_path / "notes.md"
    source.write_text(f"{file_token} and {env_token}\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["user_name", "user_name"]
    assert scanner.denylist_tokens(tmp_path) == [file_token, env_token]


def test_denylist_file_ignores_comments_and_blank_lines(tmp_path):
    real_token = "zzqq" + "-real-token"
    commented_token = "zzqq" + "-commented-token"
    _write_denylist(
        tmp_path,
        f"# {commented_token} is only a comment\n\n{real_token}  # trailing note\n",
    )

    assert scanner.denylist_tokens(tmp_path) == [real_token]

    source = tmp_path / "notes.md"
    source.write_text(f"{commented_token} stays, {real_token} trips\n", encoding="utf-8")
    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["user_name"]


def test_placeholder_allow_list_wins_over_denylist(tmp_path):
    # An operator-supplied token that is a documented placeholder must never
    # flag the documentation it was meant to protect.
    _write_denylist(tmp_path, "demo\n")
    doc = tmp_path / "README.md"
    doc.write_text("Try the demo account.\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [doc])

    assert result["ok"] is True, result["findings"]


def test_denylist_file_is_exempt_from_its_own_scan(tmp_path):
    token = "zzqq" + "-self-token"
    _write_denylist(tmp_path, f"# the list of banned names\n{token}\n")

    clean = scan_public_safety(tmp_path)
    assert clean["ok"] is True, clean["findings"]

    (tmp_path / "src.py").write_text(f'owner = "{token}"\n', encoding="utf-8")
    tripped = scan_public_safety(tmp_path)

    assert [f["path"] for f in tripped["findings"]] == ["src.py"]


def test_denylist_allow_lines_exempt_product_identifiers(tmp_path):
    token = "zzqq" + "brand"
    _write_denylist(tmp_path, f"{token}\nallow: github.com/{token}\n")
    source = tmp_path / "README.md"

    source.write_text(f"git clone https://github.com/{token}/xPST.git\n", encoding="utf-8")
    assert scan_public_safety(tmp_path, [source])["ok"] is True

    # The same token outside the allowed product string is still a finding.
    source.write_text(f'git config user.name "{token}"\n', encoding="utf-8")
    assert scan_public_safety(tmp_path, [source])["ok"] is False


def test_release_notes_mention_of_the_public_handle_is_not_personal_data(tmp_path, monkeypatch):
    """`updates/latest.json` carries release notes verbatim, mentions included.

    GitHub writes them as "by @TysAIs in https://github.com/TysAIs/xPST/pull/248".
    The checked-in deny list exempts the mention form as a product identifier, or
    every CI-generated manifest would fail the public-safety gate (run
    42118923086) and the manifest PR could never be green.
    """
    (tmp_path / ".public-safety-denylist").write_text(
        (scanner.ROOT / ".public-safety-denylist").read_text(encoding="utf-8"),
        encoding="utf-8",
    )
    manifest = tmp_path / "latest.json"
    manifest.write_text(
        '{"notes": "test by @TysAIs in https://github.com/TysAIs/xPST/pull/248"}\n',
        encoding="utf-8",
    )
    assert scan_public_safety(tmp_path, [manifest])["ok"] is True

    # A personal name is still a finding outside the allowed identifiers. The
    # fixture token is synthetic ("zzqq" + "-person"): this module is scanned by
    # the gate it tests, so it must not carry a real identifier even split across
    # a concatenation -- that evasion is exactly what the audit found here.
    monkeypatch.setenv(scanner._DENYLIST_ENV, "zzqq" + "-person")
    manifest.write_text('{"notes": "maintained by ' + "zzqq" + '-person"}\n', encoding="utf-8")
    assert scan_public_safety(tmp_path, [manifest])["ok"] is False


def test_check_denylist_fails_when_list_is_empty(tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(scanner, "ROOT", tmp_path)
    monkeypatch.delenv("XPST_PUBLIC_SAFETY_DENYLIST", raising=False)

    assert scanner.main(["--check-denylist"]) == 1
    assert "Deny list is empty" in capsys.readouterr().err

    _write_denylist(tmp_path, "# only a comment\n\nzzqq" + "-token\n")

    assert scanner.main(["--check-denylist"]) == 0
    assert "Deny list loaded: 1 token" in capsys.readouterr().out


def test_checked_in_denylist_is_present_and_parsed():
    tokens = scanner.denylist_tokens(scanner.ROOT)

    assert tokens, "the checked-in deny list must never be empty"
    assert all(token == token.lower() for token in tokens)
    assert len(tokens) == len(set(tokens))
    # The product-identifier exemptions live in the same file and must parse.
    assert scanner._product_allow_pattern(scanner.ROOT) is not None


# --- No matched values in the report --------------------------------------
def test_report_never_contains_matched_values(tmp_path):
    token = "ghp_" + ("Z" * 40)
    source = tmp_path / "leak.py"
    source.write_text('TOKEN = "' + token + '"\n', encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    payload = json.dumps(result)
    assert token not in payload
    assert result["ok"] is False
    assert result["counts_by_category"] == {"github_token": 1}
    assert result["counts_by_file"] == {"leak.py": 1}


# --- Artifact scanning ----------------------------------------------------
def test_scan_zip_artifact_finds_leak(tmp_path):
    archive = tmp_path / "bundle.zip"
    payload = "ghp_" + ("B" * 40)
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr("app/config.py", 'TOKEN = "' + payload + '"\n')
        zf.writestr("app/README.md", "clean\n")

    result = scan_artifact(archive)

    assert result["ok"] is False
    assert result["counts_by_category"] == {"github_token": 1}
    assert payload not in json.dumps(result)


def test_scan_tar_artifact_finds_home_path(tmp_path):
    inner = tmp_path / "payload.txt"
    inner.write_text("built at " + MAC_HOME + "/proj/dist\n", encoding="utf-8")
    archive = tmp_path / "src.tar.gz"
    with tarfile.open(archive, "w:gz") as tf:
        tf.add(inner, arcname="pkg/payload.txt")

    result = scan_artifact(archive)

    assert result["ok"] is False
    assert result["counts_by_category"] == {"home_path_macos": 1}


def test_scan_pyinstaller_onedir_artifact(tmp_path):
    onedir = tmp_path / "xpst-engine"
    onedir.mkdir()
    (onedir / "base_library.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
    # A Mach-O/ELF style executable member: build path inside printable strings.
    exe = onedir / "xpst-engine"
    exe.write_bytes(b"\x7fELF" + b"\x00" * 4 + (MAC_HOME + "/src/xpst/engine.py").encode() + b"\x00" * 4)
    (onedir / "README.txt").write_text("clean\n", encoding="utf-8")

    result = scan_artifact(onedir)

    assert result["ok"] is False
    assert result["counts_by_category"] == {"home_path_macos": 1}
    assert any("xpst-engine" in f["path"] for f in result["findings"])


def test_artifact_scan_reports_vendored_email_as_informational(tmp_path):
    archive = tmp_path / "bundle.whl"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr(
            "pkg-1.0.dist-info/METADATA",
            "Author: Someone <" + FAKE_EMAIL + ">\n",
        )

    result = scan_artifact(archive)

    assert result["ok"] is True
    assert result["findings"] == []
    assert len(result["informational_findings"]) == 1


def test_artifact_scan_passes_clean_bundle(tmp_path):
    archive = tmp_path / "clean.whl"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr("pkg/__init__.py", "VERSION = '1.0'\n")

    result = scan_artifact(archive)

    assert result["ok"] is True
    assert result["findings"] == []


# --- History scanning -----------------------------------------------------
def _init_repo(path: Path) -> None:
    def run(*args: str) -> None:
        subprocess.run(
            ["git", *args],
            cwd=path,
            check=True,
            capture_output=True,
            text=True,
            env={
                "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
                "HOME": str(path),
                "GIT_AUTHOR_NAME": "Tester",
                "GIT_AUTHOR_EMAIL": "tester@example.com",
                "GIT_COMMITTER_NAME": "Tester",
                "GIT_COMMITTER_EMAIL": "tester@example.com",
            },
        )

    subprocess.run(["git", "init", "-q", "-b", "main"], cwd=path, check=True, capture_output=True)
    run("config", "user.email", "tester@example.com")
    run("config", "user.name", "Tester")
    (path / "readme.md").write_text("hello\n", encoding="utf-8")
    run("add", "-A")
    run("commit", "-m", "initial")


def test_history_scan_reports_categories_and_commits(tmp_path):
    repo = tmp_path / "repo"
    repo.mkdir()
    _init_repo(repo)
    (repo / "build.sh").write_text("clang " + MAC_HOME + "/xpst/main.c\n", encoding="utf-8")
    subprocess.run(["git", "add", "-A"], cwd=repo, check=True, capture_output=True)
    subprocess.run(
        ["git", "commit", "-m", "leak"],
        cwd=repo,
        check=True,
        capture_output=True,
        env={"PATH": "/usr/bin:/bin", "HOME": str(repo), "GIT_AUTHOR_NAME": "T",
             "GIT_AUTHOR_EMAIL": "t@example.com", "GIT_COMMITTER_NAME": "T",
             "GIT_COMMITTER_EMAIL": "t@example.com"},
    )
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, check=True,
                          capture_output=True, text=True).stdout.strip()

    result = scan_history(repo)

    assert result["mode"] == "history"
    assert result["ok"] is False
    assert "home_path_macos" in result["counts_by_category_commits"]
    assert head in result["category_commits"]["home_path_macos"]
    assert result["raw_values_recorded"] is False
    assert MAC_HOME not in json.dumps(result)


def test_history_scan_clean_repo(tmp_path):
    repo = tmp_path / "clean"
    repo.mkdir()
    _init_repo(repo)

    result = scan_history(repo)

    assert result["ok"] is True
    assert result["categories"] == []
    assert result["commits_scanned"] >= 1


# --- Module import contract ----------------------------------------------
def test_module_exposes_expected_entrypoints():
    assert callable(scanner.scan_public_safety)
    assert callable(scanner.scan_artifact)
    assert callable(scanner.scan_history)
    assert callable(scanner.scan_text)


def test_main_exits_nonzero_on_findings(tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(scanner, "ROOT", tmp_path)
    (tmp_path / "leak.py").write_text('T = "' + GITHUB_TOKEN + '"\n', encoding="utf-8")

    code = scanner.main(["--no-fail"])
    out = capsys.readouterr().out
    assert code == 0
    assert "github_token" in out


def test_cli_report_file_written(tmp_path, monkeypatch):
    monkeypatch.setattr(scanner, "ROOT", tmp_path)
    (tmp_path / "ok.md").write_text("clean\n", encoding="utf-8")
    report = tmp_path / "report.json"

    code = scanner.main(["--report", str(report), "--json"])

    assert code == 0
    assert json.loads(report.read_text(encoding="utf-8"))["ok"] is True


# --- CI wiring for the private half of the deny list ----------------------
CI_SCANNER_WORKFLOWS = ("public-safety.yml", "ci.yml", "security-scan.yml")
DENYLIST_SECRET_REF = "${{ secrets.XPST_PUBLIC_SAFETY_DENYLIST }}"


def _ci_scanner_steps() -> list[tuple[str, str, dict, dict]]:
    """Return ``(workflow, job id, job env, step)`` for every scanner step."""
    import yaml  # local import: only this wiring test needs a YAML parser

    found: list[tuple[str, str, dict, dict]] = []
    workflows = scanner.ROOT / ".github" / "workflows"
    for name in CI_SCANNER_WORKFLOWS:
        data = yaml.safe_load((workflows / name).read_text(encoding="utf-8"))
        for job_id, job in (data.get("jobs") or {}).items():
            for step in job.get("steps") or []:
                if "scan_public_safety.py" in (step.get("run") or ""):
                    found.append((name, job_id, job.get("env") or {}, step))
    return found


def test_every_ci_scanner_step_receives_the_private_denylist_from_the_secret():
    """The identifiers that may never be committed must reach CI as a secret.

    The deny list has two halves: the checked-in file carries the tokens that
    are safe to publish, and the personal identifiers arrive through
    ``XPST_PUBLIC_SAFETY_DENYLIST``. A scanner step that does not receive that
    variable silently enforces the narrower list -- which is exactly how the
    recreated repository shipped, with five personal tokens policed nowhere.
    This asserts the wiring only; CI never prints the secret's value.
    """
    steps = _ci_scanner_steps()

    wired_workflows = {name for name, _job_id, _job_env, _step in steps}
    assert wired_workflows == set(CI_SCANNER_WORKFLOWS), "a workflow no longer runs the scanner"
    for name, job_id, job_env, step in steps:
        env = {**job_env, **(step.get("env") or {})}
        assert env.get("XPST_PUBLIC_SAFETY_DENYLIST") == DENYLIST_SECRET_REF, (
            f"{name}:{job_id}: {step.get('name')} runs the public-safety scanner "
            "without the XPST_PUBLIC_SAFETY_DENYLIST repository secret"
        )


# --- Hashed deny-list entries ---------------------------------------------
# The maintainer's own identifiers must not sit in a public repository, not even
# in the file whose job is to ban them. A `sha256:<hex>` entry keeps the gate
# working while removing the plaintext; these tests pin both directions.
def _sha_entry(token: str) -> str:
    import hashlib

    return "sha256:" + hashlib.sha256(token.encode("utf-8")).hexdigest()


def test_hashed_denylist_entry_flags_the_token(tmp_path):
    token = "zzqq" + "-hashed-token"
    _write_denylist(tmp_path, f"{_sha_entry(token)}\n")
    source = tmp_path / "notes.md"
    source.write_text(f"builds run on {token}\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["user_name"]
    assert token not in json.dumps(result)


def test_hashed_denylist_entry_is_case_insensitive(tmp_path):
    token = "zzqq" + "-hashed-token"
    _write_denylist(tmp_path, f"{_sha_entry(token)}\n")
    source = tmp_path / "notes.md"
    source.write_text(f"builds run on {token.upper()}\n", encoding="utf-8")

    assert [f["kind"] for f in scan_public_safety(tmp_path, [source])["findings"]] == ["user_name"]


def test_hashed_denylist_entry_does_not_fire_inside_a_longer_word(tmp_path):
    token = "zzqq" + "-hashed-token"
    _write_denylist(tmp_path, f"{_sha_entry(token)}\n")
    source = tmp_path / "notes.md"
    source.write_text(f"prefix{token}suffix\n", encoding="utf-8")

    assert scan_public_safety(tmp_path, [source])["ok"] is True


def test_hashed_denylist_env_is_unioned_with_the_file(tmp_path, monkeypatch):
    file_token = "zzqq" + "-file-token"
    env_token = "zzqq" + "-env-token"
    _write_denylist(tmp_path, f"{_sha_entry(file_token)}\n")
    monkeypatch.setenv(scanner._DENYLIST_SHA_ENV, _sha_entry(env_token))
    source = tmp_path / "notes.md"
    source.write_text(f"{file_token} and {env_token}\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    # One finding per blob, exactly like the plaintext half: the deny list is a
    # gate, not a census, and a finding never carries the value.
    assert [f["kind"] for f in result["findings"]] == ["user_name"]


def test_checked_in_denylist_has_no_plaintext_personal_tokens():
    """The owner's own identifiers must be hashed, not published.

    The audit found five owner-attributed handle/domain tokens committed in
    plaintext under a comment naming them as the maintainer's. A plaintext entry
    is only acceptable for a token that is safe to publish; the personal ones
    must be `sha256:` entries or live in the environment.
    """
    tokens, _allowed = scanner._read_denylist_file(scanner.ROOT)
    plaintext = [token for token in tokens if not scanner._is_sha_entry(token)]

    # `tysais` is the public GitHub organisation, which D-2 permits as a product
    # identifier (it is in the `allow:` lines). Nothing else may be plaintext.
    assert plaintext == ["tysais"], plaintext
    assert scanner.denylist_sha256(scanner.ROOT), "the hashed half must not be empty"


def test_check_denylist_reports_the_hashed_half(tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(scanner, "ROOT", tmp_path)
    monkeypatch.delenv(scanner._DENYLIST_ENV, raising=False)
    monkeypatch.delenv(scanner._DENYLIST_SHA_ENV, raising=False)
    _write_denylist(tmp_path, f"{_sha_entry('zzqq' + '-token')}\n")

    assert scanner.main(["--check-denylist"]) == 0
    out = capsys.readouterr().out
    assert "1 token(s)" in out
    assert "1 hashed" in out


# --- Private host agent profile paths -------------------------------------
def test_agent_profile_path_is_a_finding(tmp_path):
    source = tmp_path / "notes.md"
    source.write_text("ran in ~/.hermes/profiles/" + "zzqq" + "/cache\n", encoding="utf-8")

    result = scan_public_safety(tmp_path, [source])

    assert [f["kind"] for f in result["findings"]] == ["agent_profile_path"]


def test_agent_profile_path_windows_separator_is_a_finding(tmp_path):
    source = tmp_path / "notes.md"
    source.write_text("C:\\x\\.hermes\\profiles\\" + "zzqq" + "\\y\n", encoding="utf-8")

    assert [f["kind"] for f in scan_public_safety(tmp_path, [source])["findings"]] == ["agent_profile_path"]


def test_agent_profile_placeholder_is_clean(tmp_path):
    source = tmp_path / "notes.md"
    source.write_text(
        "~/.hermes/" + "profiles/example/cache\n~/.hermes/" + "profiles/xpst/cache\n", encoding="utf-8"
    )

    assert scan_public_safety(tmp_path, [source])["ok"] is True


# --- Realistic post identifiers -------------------------------------------
# A captured live post id is the leak the audit found 42 times. Synthetic
# fixtures use fic-* ids, exampleVid01-style placeholders, or snowflakes whose
# decoded timestamp is outside the product's lifetime.
# Assembled from fragments for the same reason as the values above: this module
# is scanned by the gate it tests, and a contiguous real id in the source would
# itself be a finding.
REAL_X_SNOWFLAKE = "2099499691" + "050422512"
REAL_TIKTOK_SNOWFLAKE = "7690634662" + "598757662"
REAL_YOUTUBE_ID = "RZ6i" + "-0HM5dM"
REAL_INSTAGRAM_CODE = "DdQj" + "3rWCn66"


def test_real_x_snowflake_is_a_finding(tmp_path):
    source = tmp_path / "fixture.json"
    source.write_text('{"id": "' + REAL_X_SNOWFLAKE + '"}\n', encoding="utf-8")

    assert [f["kind"] for f in scan_public_safety(tmp_path, [source])["findings"]] == ["fixture_post_id"]


def test_real_tiktok_snowflake_is_a_finding(tmp_path):
    source = tmp_path / "fixture.json"
    source.write_text('{"item_id": "' + REAL_TIKTOK_SNOWFLAKE + '"}\n', encoding="utf-8")

    assert [f["kind"] for f in scan_public_safety(tmp_path, [source])["findings"]] == ["fixture_post_id"]


def test_real_youtube_id_in_a_post_url_is_a_finding(tmp_path):
    source = tmp_path / "t.py"
    source.write_text('u = "https://youtube.com/shorts/' + REAL_YOUTUBE_ID + '"\n', encoding="utf-8")

    assert [f["kind"] for f in scan_public_safety(tmp_path, [source])["findings"]] == ["fixture_post_id"]


def test_real_instagram_code_in_a_post_url_is_a_finding(tmp_path):
    source = tmp_path / "t.py"
    source.write_text('u = "https://www.instagram.com/reel/' + REAL_INSTAGRAM_CODE + '/"\n', encoding="utf-8")

    assert [f["kind"] for f in scan_public_safety(tmp_path, [source])["findings"]] == ["fixture_post_id"]


def test_real_post_id_as_a_video_id_value_is_a_finding(tmp_path):
    source = tmp_path / "t.py"
    source.write_text('VIDEO_ID = "' + REAL_YOUTUBE_ID + '"\n', encoding="utf-8")

    assert [f["kind"] for f in scan_public_safety(tmp_path, [source])["findings"]] == ["fixture_post_id"]


def test_synthetic_snowflake_prefixes_are_clean(tmp_path):
    source = tmp_path / "fixture.json"
    source.write_text(
        '{"a": "1900000000000000001", "b": "7000000000000000001", "c": "1800000000000000001"}\n',
        encoding="utf-8",
    )

    assert scan_public_safety(tmp_path, [source])["ok"] is True


def test_public_api_docs_snowflake_is_clean(tmp_path):
    # Decodes to 2019 for X, seven years before the product existed.
    source = tmp_path / "fixture.json"
    source.write_text('{"media_id": 1145033854441414656}\n', encoding="utf-8")

    assert scan_public_safety(tmp_path, [source])["ok"] is True


def test_public_vendor_example_id_is_clean(tmp_path):
    source = tmp_path / "t.py"
    source.write_text('u = "https://youtube.com/shorts/dQw4w9WgXcQ"\n', encoding="utf-8")

    assert scan_public_safety(tmp_path, [source])["ok"] is True


def test_synthetic_placeholder_ids_are_clean(tmp_path):
    source = tmp_path / "t.py"
    source.write_text('VIDEO_ID = "exampleVid01"\npost_id = "fic-yt-0001"\n', encoding="utf-8")

    assert scan_public_safety(tmp_path, [source])["ok"] is True


def test_bare_base64_run_outside_post_id_context_is_clean(tmp_path):
    # An 11-character base64 run in an SVG or a lockfile is not a post id.
    source = tmp_path / "t.py"
    source.write_text('blob = "RZExkuD9lJL"\n', encoding="utf-8")

    assert scan_public_safety(tmp_path, [source])["ok"] is True


def test_fixture_id_pragma_exempts_a_realistic_id(tmp_path):
    source = tmp_path / "t.py"
    source.write_text('x = "' + REAL_YOUTUBE_ID + '"  # public-safety: allow-fixture-id\n', encoding="utf-8")

    assert scan_public_safety(tmp_path, [source])["ok"] is True


def test_fixture_id_pragma_does_not_exempt_the_next_line(tmp_path):
    source = tmp_path / "t.py"
    source.write_text(
        "# public-safety: allow-fixture-id\nVIDEO_ID = \"" + REAL_YOUTUBE_ID + "\"\n", encoding="utf-8"
    )

    assert [f["kind"] for f in scan_public_safety(tmp_path, [source])["findings"]] == ["fixture_post_id"]
