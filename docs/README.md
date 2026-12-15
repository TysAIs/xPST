# xPST Documentation

**Free, local-first, provider-agnostic cross-posting for short-form video**

Automatically distribute short-form video from configured sources to connected destinations. xPST includes eight publish destinations — YouTube, Instagram, X/Twitter, TikTok, Threads, Facebook Pages, Rumble and (opt-in) Bluesky — plus Messenger messaging/auto-reply and local-file sourcing, but current availability is not uniform. See [INSTALL.md](INSTALL.md#capability-truth-table) for the live-verified, source-only, and disabled states.

---

## Table of Contents

1. [Quick Start](#quick-start)
2. [Installation](#installation)
3. [Configuration](#configuration)
4. [Authentication](#authentication)
5. [Usage](#usage)
6. [CLI Reference](#cli-reference)
7. [MCP Server](#mcp-server)
8. [Dashboard API](#dashboard-api)
9. [Architecture](#architecture)
10. [Security](#security)
11. [Troubleshooting](#troubleshooting)
12. [Contributing](#contributing)

---

## Quick Start

For a packaged desktop install, start with [INSTALL.md](INSTALL.md). PyPI is not
published yet; the source-install path is:

```bash
# Clone and install from source
git clone https://github.com/TysAIs/xPST.git
cd xPST
pip install -e .

# Run interactive setup wizard
xpst setup

# Check for new videos and cross-post to configured destinations
xpst run

# Or watch continuously
xpst watch
```

---

## Installation

### From PyPI (not available yet)

`pip install xpst` currently returns a package-not-found error because the
PyPI JSON endpoint is HTTP 404. Use the source path above or a desktop asset
from [INSTALL.md](INSTALL.md).

### From source

```bash
git clone https://github.com/TysAIs/xPST.git
cd xPST
pip install -e .
```

### System requirements

- Python 3.10+
- FFmpeg (for video encoding)
- yt-dlp (installed automatically)

```bash
# macOS
brew install ffmpeg

# Ubuntu/Debian
sudo apt install ffmpeg

# Windows
winget install Gyan.FFmpeg
```

---

## Configuration

Configuration is stored in `~/.xpst/config.yaml`. The setup wizard (`xpst setup`) creates this file interactively.

### Configuration Structure

```yaml
# Accounts for each platform
accounts:
  tiktok:
    username: "your_username"           # TikTok username to fetch from
    cookies_from_browser: false          # Use browser cookies for auth
    cookies_file: "~/.xpst/credentials/tiktok_cookies.txt"

  youtube:
    enabled: true
    client_secrets: "~/.xpst/credentials/youtube_client_secrets.json"
    token_file: "~/.xpst/credentials/youtube_token.json"

  x:
    enabled: true
    cookies_file: "~/.xpst/credentials/x_cookies.json"

  instagram:
    enabled: true
    session_file: "~/.xpst/credentials/instagram_session.json"
    username: "your_username"

# Video processing settings
video:
  download_dir: "~/.xpst/downloads"
  cleanup_after_post: false
  encoding:
    youtube:
      passthrough: false
      resolution: 1080
      bitrate: "8M"
      profile: "high"
      gop: 15
      fps: 30
    instagram:
      resolution: 720
      crf: 23
      maxrate: "3500k"
      profile: "main"
      level: "3.0"
      gop: 72
      fps: 30
    x:
      resolution: 1080
      bitrate: "10M"
      profile: "high"
      level: "4.0"
      gop: 90
      fps: 30

# Reliability settings
reliability:
  max_retries: 3
  retry_backoff: 2
  circuit_breaker_threshold: 5
  circuit_breaker_reset: 3600

# Anti-bot settings
anti_bot:
  enabled: true
  min_delay: 2.0
  max_delay: 10.0
  jitter: 0.3

# Scheduling
schedule:
  check_interval: 900          # 15 minutes
  enabled: true
  catch_up_max_hours: 24

# Monitoring
monitoring:
  log_level: "INFO"
  log_file: "~/.xpst/logs/xpst.log"
  log_rotation: "10 MB"
  healthcheck_port: 8080
  enable_metrics: true

# Notifications (optional)
notifications:
  enabled: false
  discord_webhook_url: ""
  telegram_bot_token: ""
  telegram_chat_id: ""
  notify_on_error: true
  notify_on_post: false

# Dashboard auth
dashboard_username: "admin"
dashboard_password_hash: ""  # bcrypt hash, set via xpst config set
```

### Environment Variables

All settings can be overridden with `XPST_` prefix:

```bash
XPST_ACCOUNTS_TIKTOK_USERNAME=myuser
XPST_VIDEO_DOWNLOAD_DIR=/data/videos
XPST_MONITORING_LOG_LEVEL=DEBUG
```

---

## Authentication

### TikTok

Uses yt-dlp with browser cookies:

```bash
# Option 1: Browser cookies (automatic)
xpst auth tiktok

# Option 2: Manual cookies file
# Export cookies from browser and save to ~/.xpst/credentials/tiktok_cookies.txt
```

### YouTube

OAuth2 with Google Cloud Console:

```bash
xpst auth youtube
# Opens browser for Google OAuth consent
# Creates client_secrets.json and token.json
```

### X/Twitter

Cookie-based via twikit:

```bash
xpst auth x
# Enter username/password, saves cookies to x_cookies.json
```

### Instagram

Graph API (recommended) or session-based via instagrapi:

```bash
xpst auth instagram
# Graph API: enter IG user ID + access token
# Session mode: enter username/password, saves session file
```

### Threads

Threads is an opt-in destination integration, but its current live state is
disabled/unauthenticated. The setup path below is configuration guidance only:

```bash
xpst auth threads
# Enter Threads API token + user ID when the integration is enabled
```

### Messenger

Messenger is an opt-in messaging/auto-reply integration, not a video-posting
target. Its current live state is disabled/unauthenticated:

```bash
xpst auth messenger
# Enter Page Access Token + App Secret + verify token when enabled
```

See [INSTALL.md](INSTALL.md#capability-truth-table) before enabling either
integration. Messenger is an **opt-in auto-reply/chatbot** option (ManyChat-lite),
not a video-posting target. See [setup-messenger.md](setup-messenger.md).

---

## Usage

### One-time run

```bash
# Standard TikTok source → live-verified YouTube/X destinations (the Python engine also publishes Instagram; the Rust engine does not yet wire it)
xpst run

# Bidirectional mode, limited to providers that are configured and available
xpst run --bidirectional

# Dry run (show what would happen)
xpst run --dry-run --json

# Counted rate-limit dry run: no credentials, no network, reproducible counts.
# This is the evidence that gates un-pausing live posting —
# see docs/RATE-LIMIT-DRY-RUN.md
python -m xpst.rate_limit_dry_run --json /tmp/xpst-dry-run.json

# Custom config
xpst --config /path/to/config.yaml run
```

### Continuous watching

```bash
# Watch every 15 minutes (default)
xpst watch

# Custom interval
xpst watch --interval 300

# Bidirectional mode
xpst watch --bidirectional
```

### Manual posting

```bash
# Single video
xpst post -v video.mp4 -c "My caption"

# Carousel (multiple images/videos)
xpst post -v img1.jpg -v img2.jpg -v img3.jpg -c "Carousel post"

# Text post (no media at all: X and Threads publish it directly)
xpst post --text "Shipping the text-post path today." -p x,threads

# Specific platforms
xpst post -v video.mp4 -c "Test" -p youtube,instagram

# Ask for unlisted/private instead of public (YouTube, and TikTok Direct Post;
# a destination whose route cannot honour it is refused, not posted publicly)
xpst post -v video.mp4 -c "Test" -p youtube --visibility unlisted
```

Deleting accepts the platform's own post id or the full post URL, not just
xPST's internal id:

```bash
xpst delete exampleVid01 -p youtube --yes
xpst delete https://youtube.com/shorts/exampleVid01 -p youtube --yes
```

### Health checks

```bash
# Full health check (platforms + sources + quotas)
xpst health --json

# Status summary
xpst status --json
```

### Backfill historical content

```bash
# Retry failed posts
xpst backfill --limit 10

# Dry run
xpst backfill --dry-run --json
```

### Configuration management

```bash
# Show config
xpst config show --json

# Validate config
xpst config validate

# Set value
xpst config set accounts.youtube.enabled false

# Export/import
xpst config export backup.yaml
xpst config import backup.yaml
```

---

## CLI Reference

### Global Options

| Option | Description |
|--------|-------------|
| `-c, --config PATH` | Config file path |
| `-v, --verbose` | Enable debug logging |
| `-q, --quiet` | Suppress decorative output |
| `--json` | Machine-readable JSON output |

### Commands

| Command | Description |
|---------|-------------|
| `run` | Check for new videos and post |
| `watch` | Continuous monitoring |
| `post` | Manual post |
| `health` | Platform connectivity test |
| `status` | Statistics and health |
| `backfill` | Retry failed posts |
| `auth` | Platform authentication |
| `connect` | Streamlined account connect |
| `config` | Configuration management |
| `schedule` | Scheduled posts |
| `logs` | View logs |
| `diagnostics` | Export a redacted support bundle |
| `dashboard` | Launch web API dashboard |
| `mcp` | Start MCP server |
| `setup` | Interactive setup wizard |
| `update` | Update dependencies |
| `version` | Show version info |
| `app` | Native desktop app |

### Exit Codes

| Code | Name | Description |
|------|------|-------------|
| 0 | EXIT_SUCCESS | Success |
| 1 | EXIT_GENERAL | General error |
| 2 | EXIT_CONFIG_ERROR | Configuration error (also Click usage errors) |
| 3 | EXIT_AUTH_FAILURE | Authentication failed |
| 4 | EXIT_RATE_LIMIT | Rate limited by platform |
| 10 | EXIT_PLATFORM_UNAVAILABLE | Platform API unavailable |

### JSON Output

All commands support `--json` for machine-readable output. JSON is automatic when stdout is piped:

```bash
xpst run --json
# {"status": "ok", "results": [...]}

xpst health --json
# {"sources": {...}, "platforms": {...}, "circuit_breakers": {...}}
```

---

## MCP Server

The MCP (Model Context Protocol) server allows AI assistants to control xPST.

### Starting the server

```bash
xpst mcp
```

<!-- BEGIN GENERATED DOCS README TOOL INDEX -->

### Available Tools

xPST exposes 47 MCP tools. See [MCP_TOOLS.md](MCP_TOOLS.md) for full schemas.

| Tool | Description |
|------|-------------|
| `xpst_run` | Check for new videos and cross-post them to configured platforms. A batch whe… |
| `xpst_post` | Post to platforms: one local video/image file, a carousel (carousel_paths), o… |
| `xpst_analytics` | Per-post and per-platform engagement metrics (views, likes, comments, shares)… |
| `xpst_cross_post_analytics` | Cross-post correlation analytics (B1): one video posted to multiple platforms… |
| `xpst_followers` | Follower counts per platform with growth history. Returns total followers acr… |
| `xpst_best_time` | Best time to post per platform, based on engagement history. Analyzes when yo… |
| `xpst_security_audit` | Run an automated security check on the xPST installation. Verifies credential… |
| `xpst_suggest_caption` | Generate AI caption suggestions for a video file. Uses the video's transcript… |
| `xpst_generate_ideas` | Generate post ideas for a content topic (AI content studio). Uses the KB LLM… |
| `xpst_transcript` | Get the transcript for a video by its content_hash or video_id. Returns the f… |
| `xpst_search` | Search the knowledge base for nuggets, clips, and topics. Returns matching kn… |
| `xpst_activity` | List recorded platform failures with targeted retry or review actions (read-o… |
| `xpst_schedule_list` | List scheduled posts (pending, completed, failed) with times and targets |
| `xpst_schedule_add` | Schedule a post for later: local video file + caption + ISO-8601 time, option… |
| `xpst_schedule_cancel` | Cancel a scheduled post by entry id — the MCP equivalent of `xpst schedule re… |
| `xpst_schedule_pause` | Pause the schedule queue — the MCP equivalent of `xpst schedule pause`. No sc… |
| `xpst_schedule_resume` | Release a paused schedule queue — the MCP equivalent of `xpst schedule resume… |
| `xpst_failures_retry` | Retry ONE recorded upload failure, identified by video_id + platform — the MC… |
| `xpst_health` | Test connectivity to all platforms and sources (no uploads) |
| `xpst_status` | Show cross-posting statistics and health status |
| `xpst_rate_limit_status` | Read-only view of active rate-limit cooldowns: per platform the remaining sec… |
| `xpst_backfill` | Retry failed or incomplete posts from history. `attempted` / `successful` are… |
| `xpst_config_show` | Display current configuration (with sensitive values masked) |
| `xpst_auth_status` | Show live authentication status and the truthful per-platform badge (connecte… |
| `xpst_byo_app` | Bring-your-own developer app setup: report (masked) which platforms have a lo… |
| `xpst_bio_get` | Get the link-in-bio page URL and its current configuration. Returns the publi… |
| `xpst_capabilities` | Return the canonical role-aware provider catalog AND the content contract wit… |
| `xpst_preflight` | Resolve the per-destination plan BEFORE anything is published: for each desti… |
| `xpst_readiness` | Return local setup readiness and actionable blockers without starting the pos… |
| `xpst_auth_start` | Return a human-only authentication action plan; never opens a browser or acce… |
| `xpst_providers` | List supported content sources and posting destinations with capabilities |
| `xpst_disconnect` | Disconnect a platform: remove its stored account credentials (tokens, cookies… |
| `xpst_delete` | Delete a post for REAL on the platform and remove its local record. Calls the… |
| `messenger_send` | Send a text message to a Messenger recipient (page-scoped PSID) via the Meta… |
| `messenger_set_rules` | Configure the Messenger ManyChat-lite auto-reply rules. Provide a keyword->re… |
| `xpst_messenger_check_comments` | Fetch recent comments on an Instagram or Facebook post and auto-reply per the… |
| `kb_add` | Ingest a local file or URL into the knowledge base |
| `kb_query` | Return stored knowledge nuggets whose text matches the query |
| `kb_organize` | Discover areas, tag difficulty, and assign nuggets |
| `kb_areas` | List discovered knowledge areas in course order (beginner -> advanced) |
| `xpst_setup_start` | Start or return the shared resumable setup transaction |
| `xpst_setup_status` | Read the shared setup transaction and pending human actions |
| `xpst_setup_resume` | Resume setup with safe step state or caller-verified readiness |
| `xpst_setup_reset` | Reset the shared setup transaction and its recovery copies |
| `xpst_stream` | Live-stream relay status: every platform's ingest path (api/manual/unsupporte… |
| `xpst_chat` | Read-only live chat from Twitch, YouTube and Kick as ONE merged timeline. Eac… |
| `xpst_publish_job` | The unified publish job: ONE request envelope with the destination as a field… |

<!-- END GENERATED DOCS README TOOL INDEX -->

### Example: Using with Claude Desktop

Add to `claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "xpst": {
      "command": "xpst",
      "args": ["mcp"]
    }
  }
}
```

Then in Claude:

> "Check for new TikTok videos and cross-post them to YouTube Shorts"

---

## Dashboard API

Launch the web API dashboard:

```bash
# Default port 8080
xpst dashboard

# Custom port and host
xpst dashboard --port 9000 --host 127.0.0.1
```

### Endpoints

| Endpoint | Description | Auth |
|----------|-------------|------|
| `GET /health` | Aggregated health status | No |
| `GET /metrics` | Prometheus metrics | No |
| `GET /state` | Cross-posting statistics | Yes |
| `GET /analytics` | Detailed analytics | Yes |
| `GET /history` | Post history | Yes |

### Authentication

Read-only endpoints use Basic auth with `dashboard_username` and bcrypt
`dashboard_password_hash` from config (open on loopback when neither is set).

Every **mutating** endpoint (`POST /api/post`, `/api/connect/{platform}`,
`/api/onboarding*`, `/api/preflight`, `/bio/edit`) always requires the dashboard
API token, whether or not Basic auth is configured — loopback is not an
authorisation boundary. Print it with `xpst auth api-token` and send it as
`Authorization: Bearer <token>` or `X-API-Token: <token>`.

```bash
# Set password (protects reads too)
xpst config set monitoring.dashboard_password mypassword
```

---

## Architecture

### Core Components

```
xpst/
├── cli.py              # Click-based CLI with JSON/TTY detection
├── config.py           # Configuration management (YAML + env + defaults)
├── engine.py           # Canonical CrossPostEngine (orchestration + services)
├── state.py            # StateManager compat wrapper
├── state_manager.py    # Business logic for state
├── state_store.py      # Atomic I/O, locking, corruption recovery
├── analytics.py        # Cross-platform analytics collector
├── analytics_store.py # Persistent analytics (SQLite)
├── anti_bot.py         # Anti-bot pacing and human-like behavior
├── connect.py          # Platform connection wizards
├── platforms/          # Platform uploaders (one module per destination)
│   ├── base.py         # Abstract base + registry
│   ├── youtube.py      # YouTube (OAuth2, Data API v3)
│   ├── instagram.py    # Instagram (Graph API / instagrapi)
│   ├── x.py            # X/Twitter (twikit cookies / API v2)
│   ├── tiktok.py       # TikTok (source + draft/browser/zernio destination; public Direct Post pending audit)
│   ├── threads.py      # Threads (Meta API)
│   ├── messenger.py    # Messenger (static page token, auto-reply)
│   ├── facebook.py     # Facebook Pages (Graph API)
│   ├── bluesky.py      # Bluesky (AT Protocol, opt-in)
│   ├── rumble.py       # Rumble (partner key, or manual handoff)
│   ├── tiktok_browser.py  # TikTok browser-native publisher (opt-in, unofficial)
│   └── zernio_tiktok.py   # TikTok via the rented zernio aggregator (implemented, not connected)
├── sources/            # Video sources (yt-dlp based)
│   ├── base.py         # Abstract base + registry
│   ├── tiktok.py       # TikTok source
│   ├── youtube.py      # YouTube source
│   ├── x.py            # X source
│   ├── instagram.py    # Instagram source
│   └── local.py        # Local files
├── services/           # Service layer
│   ├── source_service.py  # Source video discovery
│   └── upload_service.py  # Upload orchestration
├── utils/              # Shared utilities
│   ├── logger.py       # Structured logging
│   ├── credentials.py  # OS keychain + encrypted fallback
│   ├── circuit_breaker.py
│   ├── quota.py        # API quota tracking
│   ├── retry.py        # Retry with backoff
│   ├── retry_policy.py # @retryable decorator
│   ├── audit_logger.py # MCP audit logging
│   ├── sessions.py     # SessionManager (auth consolidation)
│   ├── video.py        # FFmpeg encoding per platform
│   └── platform.py     # Cross-platform paths
├── mcp/                # MCP server (47 tools)
│   └── server.py       # stdio MCP server with audit logging
├── dashboard/          # Web API dashboard
│   ├── server.py       # FastAPI server
│   └── analytics.py    # Analytics aggregator
├── knowledge/          # Content knowledge base
│   ├── ingest/         # Transcription + extraction
│   ├── organize/       # Clustering + difficulty
│   ├── store/          # Vector + JSON storage
│   └── llm/            # LLM client + embeddings
├── chat/               # Read-only live chat: Twitch/YouTube/Kick merged timeline
└── config_migration.py # Config version migrations
```

### Use-Case Layer

Business logic is separated into use-cases with dependency injection:

```python
# Use-cases receive dependencies via constructor
class CrossPostVideoUseCase:
    def __init__(self, deps: UseCaseDependencies):
        self.deps = deps
    
    async def execute(self, video_id, caption, platforms=None):
        # Pure business logic, no direct I/O
        pass
```

This enables:
- Unit testing with mocks
- Parallel execution
- Clean separation of concerns

---

## Security

### Credential Storage

1. **Encrypted file fallback** (default)
   - Fernet-encrypted `.enc` values with scrypt-derived keys
2. **OS Keychain** (opt-in with `XPST_USE_KEYRING=1`)
   - macOS: Keychain
   - Windows: Credential Locker
   - Linux: Secret Service

### Dashboard Authentication

- bcrypt password hashing (cost factor 12)
- Basic auth over HTTPS recommended
- Separate username/password from platform credentials

### Network Security

- TLS for all external API calls
- No telemetry or data collection
- Local-only dashboard by default

### Data Privacy

- No video content stored permanently
- Downloaded videos cleaned up after post (configurable)
- State file contains only metadata (URLs, IDs, timestamps)

---

## Troubleshooting

### Common Issues

#### "No sessionid found in session file"
```bash
# Re-authenticate
xpst auth instagram
```

#### "YouTube credentials expired"
```bash
# Re-authenticate — xPST auto-refreshes the ACCESS token silently; this is only
# needed if the REFRESH token died (e.g. app still in Google "Testing" mode,
# which expires refresh tokens ~7 days — publish it to production instead,
# see docs/setup-youtube.md Step 7), or if you revoked xPST's access.
xpst auth youtube
```

#### "FFmpeg not found"
```bash
# Install FFmpeg
brew install ffmpeg  # macOS
sudo apt install ffmpeg  # Linux
```

#### "Rate limited"
```bash
# Wait for circuit breaker to reset (default: 1 hour)
# Or manually reset:
xpst run --dry-run  # Won't trigger API calls
```

#### "State corruption"
```bash
# State automatically recovers from backup
# Manual recovery:
cp ~/.xpst/backups/state.json.backup_YYYYMMDD_HHMMSS ~/.xpst/state.json
```

### Debug Logging

```bash
xpst -v run  # DEBUG level
xpst --quiet run  # WARNING only
```

### Health Check

```bash
xpst health --json
# Check: sources, platforms, circuit_breakers, quotas
```

---

## Contributing

### Development Setup

```bash
git clone https://github.com/TysAIs/xPST.git
cd xPST
python -m venv .venv
source .venv/bin/activate
pip install -e ".[dev]"
pre-commit install
```

### Running Tests

```bash
# All tests (800+ tests)
pytest

# Specific test file
pytest tests/test_state.py -v

# With coverage
pytest --cov=xpst --cov-report=html
```

### Code Style

```bash
# Format
ruff format .
ruff check . --fix

# Type check
mypy src/xpst
```

### Release Process

```bash
# Build and test
./scripts/release.sh

# Sign macOS binary
./scripts/sign_macos.sh
```

---

## License

Dual licensed as MIT OR Apache-2.0. See [LICENSE](../LICENSE) for details.

---

## Support

- Issues: https://github.com/TysAIs/xPST/issues
- Discussions: https://github.com/TysAIs/xPST/discussions
