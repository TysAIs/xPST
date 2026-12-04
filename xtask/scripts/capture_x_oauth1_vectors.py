#!/usr/bin/env python3
"""Capture OAuth 1.0a signature vectors from Python's own hmac/hashlib.

The Rust signer in `crates/xpst-verify/src/oauth1.rs` must produce the exact
`Authorization` header `authlib`'s `AsyncOAuth1Client` produces, because that is
what `XUploader._check_health_api_v2` signs `GET /2/users/me` with. This script
computes the signature independently (RFC 5849 §3.4, straight from `hmac` and
`hashlib`) and records the header, so the Rust test compares against Python's
arithmetic rather than against its own output.

Run from the repo root:

    python xtask/scripts/capture_x_oauth1_vectors.py --write

The fixture is `crates/xpst-verify/tests/fixtures/oauth1_vectors.json`.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import hmac
import json
from pathlib import Path
from urllib.parse import quote, urlsplit

REPO = Path(__file__).resolve().parents[2]
FIXTURE = REPO / "crates/xpst-verify/tests/fixtures/oauth1_vectors.json"

#: Synthetic credentials. Never a real key — the fixture is committed.
CREDENTIALS = {
    "consumer_key": "synthetic-api-key",
    "consumer_secret": "synthetic-api-secret",
    "access_token": "synthetic-access-token",
    "access_token_secret": "synthetic-access-token-secret",
}

#: The RFC 5849 §3.4.1 worked example, which every OAuth 1.0a implementation is
#: checked against. Its expected signature is published in the RFC itself.
RFC_CREDENTIALS = {
    "consumer_key": "xvz1evFS4wEEPTGEFPHBog",
    "consumer_secret": "kAcSOqF21Fu85e7zjz7ZN2U4ZRhfV3WpwPAoE3Z7kBw",
    "access_token": "370773112-GmHxMAgYyLbNEtIKZeRNFsMKPR9EyMZeS9weJAEb",
    "access_token_secret": "LswwdoUaIvS8ltyTt5jkRh4J50vUPVVHtR2YPi5kE",
}


def percent(value: str) -> str:
    """RFC 3986 percent-encoding with the unreserved set intact."""
    return quote(value, safe="-._~")


def signature(method: str, url: str, params: list[tuple[str, str]], credentials: dict) -> str:
    encoded = sorted((percent(k), percent(v)) for k, v in params)
    param_string = "&".join(f"{k}={v}" for k, v in encoded)
    base_url = url.split("?")[0]
    base = "&".join([method.upper(), percent(base_url), percent(param_string)])
    key = f"{percent(credentials['consumer_secret'])}&{percent(credentials['access_token_secret'])}"
    digest = hmac.new(key.encode(), base.encode(), hashlib.sha1).digest()
    return base64.b64encode(digest).decode()


def header(
    method: str,
    url: str,
    credentials: dict,
    nonce: str,
    timestamp: int,
    extra: list[tuple[str, str]] | None = None,
) -> str:
    oauth = [
        ("oauth_consumer_key", credentials["consumer_key"]),
        ("oauth_nonce", nonce),
        ("oauth_signature_method", "HMAC-SHA1"),
        ("oauth_timestamp", str(timestamp)),
        ("oauth_token", credentials["access_token"]),
        ("oauth_version", "1.0"),
    ]
    query = []
    if "?" in url:
        for pair in urlsplit(url).query.split("&"):
            if not pair:
                continue
            name, _, value = pair.partition("=")
            query.append((name, value))
    params = oauth + query + list(extra or [])
    sig = signature(method, url, params, credentials)
    signed = sorted(oauth + [("oauth_signature", sig)])
    return "OAuth " + ", ".join(f'"{percent(k)}"="{percent(v)}"' for k, v in signed)


def build() -> dict:
    cases = []
    # The RFC's own vector: a POST with a form body and a query parameter.
    rfc_params = [
        ("oauth_consumer_key", RFC_CREDENTIALS["consumer_key"]),
        ("oauth_nonce", "kYjzVBB8Y0ZFabxSWbWovY3uYSQ2pTgmZeNu2VS4cg"),
        ("oauth_signature_method", "HMAC-SHA1"),
        ("oauth_timestamp", "1318622958"),
        ("oauth_token", RFC_CREDENTIALS["access_token"]),
        ("oauth_version", "1.0"),
        ("status", "Hello Ladies + Gentlemen, a signed OAuth request!"),
        ("include_entities", "true"),
    ]
    cases.append(
        {
            "name": "rfc5849_worked_example",
            "method": "POST",
            "url": "https://api.twitter.com/1.1/statuses/update.json?include_entities=true",
            "credentials": RFC_CREDENTIALS,
            "nonce": "kYjzVBB8Y0ZFabxSWbWovY3uYSQ2pTgmZeNu2VS4cg",
            "timestamp": 1318622958,
            "body_params": [["status", "Hello Ladies + Gentlemen, a signed OAuth request!"]],
            "expected_signature": "hCtSmYh+iHYCEqBWrE7C7hYmtUk=",
        }
    )
    # The identity call this tranche actually signs.
    for name, url in (
        ("identity_get", "https://api.twitter.com/2/users/me"),
        ("identity_get_with_query", "https://api.twitter.com/2/users/me?user.fields=id"),
    ):
        cases.append(
            {
                "name": name,
                "method": "GET",
                "url": url,
                "credentials": CREDENTIALS,
                "nonce": "synthetic-nonce-0001",
                "timestamp": 1_700_000_000,
                "body_params": [],
                "expected_signature": signature(
                    "GET",
                    url,
                    [
                        ("oauth_consumer_key", CREDENTIALS["consumer_key"]),
                        ("oauth_nonce", "synthetic-nonce-0001"),
                        ("oauth_signature_method", "HMAC-SHA1"),
                        ("oauth_timestamp", "1700000000"),
                        ("oauth_token", CREDENTIALS["access_token"]),
                        ("oauth_version", "1.0"),
                    ]
                    + (
                        [("user.fields", "id")]
                        if "?" in url
                        else []
                    ),
                    CREDENTIALS,
                ),
                "expected_header": header(
                    "GET", url, CREDENTIALS, "synthetic-nonce-0001", 1_700_000_000
                ),
            }
        )
    return {"cases": cases}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="write the fixture")
    args = parser.parse_args()
    payload = build()
    text = json.dumps(payload, indent=2, sort_keys=True) + "\n"
    if args.write:
        FIXTURE.parent.mkdir(parents=True, exist_ok=True)
        FIXTURE.write_text(text)
        print(f"wrote {FIXTURE} ({len(payload['cases'])} cases)")
        return 0
    current = FIXTURE.read_text() if FIXTURE.exists() else ""
    if current != text:
        print("fixture is stale; re-run with --write")
        return 1
    print(f"fixture is current ({len(payload['cases'])} cases)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
