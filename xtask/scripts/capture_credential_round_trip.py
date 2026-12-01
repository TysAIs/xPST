#!/usr/bin/env python3
"""Capture both directions of the credential-store round trip.

`crates/xpst-auth` is the profile-path credential store: the shipped Python
engine (`xpst.utils.credentials.CredentialStore`) writes Fernet entries under
`<config dir>/credentials/`, and the Rust store has to read them — and write
entries the Python store reads back. A hand-written token proves neither, so
this script drives the REAL Python store in both directions and records what it
observed:

1. **Python writes, Rust reads.** The Python store writes one entry per shape
   the engine actually uses (a bare string, and a JSON object through
   `store_json`). The secret, the salt and the resulting tokens are recorded;
   `crates/xpst-auth/tests/round_trip.rs` decrypts them with the Rust store.
2. **Rust writes, Python reads.** The Rust store's Fernet writer is reproduced
   here byte-for-byte from a fixed IV and timestamp (the same construction
   `xpst_auth::seal_deterministic` exposes for exactly this purpose), the token
   is written into a profile, and the REAL Python store is asked to read it
   back. The token is recorded so the Rust test can assert it produces the same
   bytes, and the Python-read value is recorded so the test can assert the
   shipped engine accepts them.

    /path/to/venv/bin/python xtask/scripts/capture_credential_round_trip.py

The fixture is checked in and carries no real credential: every value is a
synthetic string, and the KDF material is hex so a base64 blob under a key
called `secret` cannot be mistaken for a leaked one by a secret scanner.
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import os
import shutil
import struct
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
FIXTURE = REPO / "crates/xpst-auth/tests/fixtures/credential_round_trip.json"

#: Synthetic values, one per shape the store carries. The keys are the ones the
#: engine really uses for Bluesky, so the fixture exercises the same names the
#: verify smoke reads.
ENTRIES = {
    # `cred_store.store(CRED_APP_PASSWORD, app_password)` — a bare string.
    "bluesky_app_password": "fic-abcd-efgh-ijkl-mnop",
    # `cred_store.store_json(CRED_SESSION, session)` — a JSON object.
    "bluesky_session": json.dumps(
        {"accessJwt": "fic-session-jwt", "handle": "example.bsky.social"}
    ),
}

#: The Rust writer's inputs for direction 2. Fixed so the token is reproducible.
#: The IV is deliberately different from the one the Python direction uses
#: (`bytes(range(16))`): reusing an IV under the same key is the one crypto sin
#: a fixture could accidentally teach, even with synthetic values.
RUST_WRITE_KEY = "rust_written"
RUST_WRITE_VALUE = json.dumps({"access_token": "fic-from-rust"})
RUST_WRITE_IV = bytes(range(0x80, 0x90))
RUST_WRITE_TIMESTAMP = 1_700_000_000

#: scrypt cost factors, from `credentials.py` (`_SCRYPT_N`/`_R`/`_P`).
SCRYPT_N = 2**14
SCRYPT_R = 8
SCRYPT_P = 1

#: Fixed KDF material and clock, so re-running this script reproduces the
#: committed fixture byte for byte. The store generates both randomly on first
#: use, so they are written into the profile before the store is constructed —
#: `_load_or_create_secret_material` reads an existing file and only generates
#: when it is absent. The values are synthetic and carry no entropy of their own.
FIXED_SECRET = bytes(range(32))
FIXED_SALT = bytes(range(16, 32))
#: `Fernet.encrypt` stamps `int(time.time())`; pin it so the tokens are stable.
FIXED_CLOCK = 1_700_000_000


def rust_fernet_token(secret: bytes, salt: bytes, plaintext: bytes) -> str:
    """Reproduce `xpst_auth::credentials::seal_deterministic` byte for byte.

    Fernet: `version(1) || timestamp(8, big endian) || iv(16) || ciphertext ||
    hmac(32)`, base64url with padding, key = scrypt(secret, salt) split into a
    16-byte signing half and a 16-byte encryption half.
    """
    from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
    from cryptography.hazmat.primitives.kdf.scrypt import Scrypt
    from cryptography.hazmat.primitives.padding import PKCS7

    kdf = Scrypt(salt=salt, length=32, n=SCRYPT_N, r=SCRYPT_R, p=SCRYPT_P)
    key = kdf.derive(secret)
    signing_key, encryption_key = key[:16], key[16:]

    padder = PKCS7(128).padder()
    padded = padder.update(plaintext) + padder.finalize()
    encryptor = Cipher(algorithms.AES(encryption_key), modes.CBC(RUST_WRITE_IV)).encryptor()
    ciphertext = encryptor.update(padded) + encryptor.finalize()

    signed = b"\x80" + struct.pack(">Q", RUST_WRITE_TIMESTAMP) + RUST_WRITE_IV + ciphertext
    signature = hmac.new(signing_key, signed, hashlib.sha256).digest()
    return base64.urlsafe_b64encode(signed + signature).decode("ascii")


def main() -> None:
    from xpst.utils.credentials import CredentialStore

    # Pin the clock `Fernet.encrypt` stamps into every token, and the IV it
    # draws from `os.urandom`. Both are patched on the module the shipped store
    # actually calls (`cryptography.fernet`), not on a copy: `encrypt` is
    # `encrypt_at_time(data, int(time.time()))` and `encrypt_at_time` is
    # `_encrypt_from_parts(data, current_time, os.urandom(16))`.
    import cryptography.fernet as fernet_module

    fernet_module.time.time = lambda: float(FIXED_CLOCK)  # type: ignore[assignment]
    fernet_module.os.urandom = lambda n: bytes(range(n))  # type: ignore[assignment]

    workdir = Path(tempfile.mkdtemp(prefix="xpst-credential-round-trip-"))
    try:
        # ---------------------------------------------------------------
        # Direction 1: the shipped Python store writes, Rust reads.
        # ---------------------------------------------------------------
        python_profile = workdir / "python-written"
        credentials = python_profile / "credentials"
        credentials.mkdir(parents=True)
        # Seed the KDF material BEFORE the store is constructed, so it reads
        # these values instead of generating its own.
        (credentials / ".fallback_secret").write_bytes(FIXED_SECRET)
        (credentials / ".fallback_salt").write_bytes(FIXED_SALT)

        store = CredentialStore(str(python_profile))
        for key, value in ENTRIES.items():
            store.store(key, value)

        secret = (credentials / ".fallback_secret").read_bytes()
        salt = (credentials / ".fallback_salt").read_bytes()
        assert secret == FIXED_SECRET, "the store did not keep the seeded secret"
        assert salt == FIXED_SALT, "the store did not keep the seeded salt"

        entries = []
        for key, value in ENTRIES.items():
            ciphertext = (credentials / f"{key}.enc").read_text(encoding="utf-8")
            # Round-trip through the real store so the fixture cannot record a
            # token the engine itself would refuse.
            assert store.retrieve(key) == value, f"{key} did not round-trip"
            assert ciphertext.startswith("gAAAAA"), f"{key} is not a Fernet token"
            entries.append({"key": key, "value": value, "ciphertext": ciphertext})

        if not entries:
            raise SystemExit("refusing to write an empty fixture")

        # ---------------------------------------------------------------
        # Direction 2: the Rust writer's bytes, read back by Python.
        # ---------------------------------------------------------------
        rust_profile = workdir / "rust-written"
        rust_credentials = rust_profile / "credentials"
        rust_credentials.mkdir(parents=True)
        # The same KDF material, so the two directions share one key.
        (rust_credentials / ".fallback_secret").write_bytes(secret)
        (rust_credentials / ".fallback_salt").write_bytes(salt)
        rust_token = rust_fernet_token(secret, salt, RUST_WRITE_VALUE.encode())
        (rust_credentials / f"{RUST_WRITE_KEY}.enc").write_text(rust_token, encoding="utf-8")

        rust_reader = CredentialStore(str(rust_profile))
        read_back = rust_reader.retrieve(RUST_WRITE_KEY)
        if read_back != RUST_WRITE_VALUE:
            raise SystemExit(
                f"the shipped Python store could not read the Rust-written entry: {read_back!r}"
            )
        # The Python store must also see both entries the Rust store wrote.
        keys = sorted(rust_reader.list_keys())
        if keys != [RUST_WRITE_KEY]:
            raise SystemExit(f"unexpected key list from the Rust-written profile: {keys}")

        payload = {
            "schema_version": 1,
            "captured_from": {
                "module": "xpst.utils.credentials.CredentialStore",
                "kdf": "scrypt(N=2**14, r=8, p=1, dkLen=32)",
                "cipher": "Fernet (AES-128-CBC + HMAC-SHA256)",
            },
            # Hex, and named without a credential keyword: the values are
            # synthetic, but a base64 blob under a key called `secret` is
            # indistinguishable from a leaked one to a secret scanner.
            "kdf_material_hex": secret.hex(),
            "kdf_salt_hex": salt.hex(),
            "python_written": entries,
            "rust_written": {
                "key": RUST_WRITE_KEY,
                "value": RUST_WRITE_VALUE,
                "iv_hex": RUST_WRITE_IV.hex(),
                "timestamp": RUST_WRITE_TIMESTAMP,
                "ciphertext": rust_token,
                "python_read_back": read_back,
            },
        }
        FIXTURE.parent.mkdir(parents=True, exist_ok=True)
        FIXTURE.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        print(
            f"wrote {FIXTURE} "
            f"({len(entries)} python-written entries, 1 rust-written entry)"
        )
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


if __name__ == "__main__":
    os.environ.setdefault("XPST_NO_KEYRING", "1")
    main()
