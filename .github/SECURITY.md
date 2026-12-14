# Security Policy

xPST takes security seriously. The full vulnerability-reporting policy and
credential-storage model live in the root [`SECURITY.md`](../SECURITY.md).

## Reporting a Vulnerability

- **Do not** open a public GitHub issue for security problems.
- Review the supported versions and disclosure timeline in
  [`SECURITY.md`](../SECURITY.md).
- Report vulnerabilities privately per the contact instructions in that file.

## Credential Storage

Store-managed credentials are encrypted at rest: an encrypted Fernet file store
is the default, and the OS keychain (macOS Keychain / Windows Credential Locker
/ Linux Secret Service) is an opt-in backend. That is **not** the whole picture,
and this file used to claim otherwise.

Three library-native files under `~/.xpst/credentials/` are **plaintext by
design** and are required at runtime, because the platform libraries parse and
rewrite them directly and no encrypted fallback exists on those paths:
`youtube_token.json`, `x_cookies.json` and `instagram_session.json`. They are
written `0600` in a `0700` directory, which protects them from other local users
but not from backups, dotfile sync, or any process running as the same user.

Treat `~/.xpst/` as secret material. The root [`SECURITY.md`](../SECURITY.md)
states exactly what "encrypted at rest" covers and why those three files are
exempt; [`src/xpst/utils/credentials.py`](../src/xpst/utils/credentials.py) is
the store implementation.
