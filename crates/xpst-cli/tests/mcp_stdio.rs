//! The Rust MCP server speaks the Python server's wire.
//!
//! `xpst mcp start` is a stdio server: it never exits, so it cannot be a
//! `local_surface` row (that harness runs a command to completion and compares
//! its stdout). This test drives the real binary over stdin/stdout — the same
//! protocol an agent speaks — and holds every response to a capture from the
//! shipped Python server (`xtask/scripts/capture_mcp_stdio.py`).
//!
//! What is compared, and why:
//!
//! * `initialize` — the negotiated revision, the capabilities document and the
//!   server identity, verbatim. `capabilities.tools.listChanged` is `false` in
//!   both; rmcp's `enable_tools()` omits the field, which is a different wire
//!   document for the same capability.
//! * `tools/list` — the count, the ordered names and an FNV-1a digest of the
//!   parsed tool array with sorted keys. The digest is order-insensitive on
//!   purpose: the Python SDK re-serializes `inputSchema` in its own key order
//!   for the negotiated revision, so a byte comparison would pin the SDK's
//!   normalisation rather than the surface. The schema *content* is pinned by
//!   `crates/xpst-mcp/tests/fixtures/python_tool_registry.json`.
//! * `tools/call` — `isError` and the exact `content[0].text` body. Python
//!   serves `json.dumps` output there, so the body is the parity surface: a
//!   tool that renders its payload differently (sorted keys, compact
//!   separators) is a different document to an agent that parses the text.
//!
//! The three scenarios differ only in the environment, because the consent
//! guards are read from it: a mutating call is refused by default, refused
//! outright under `XPST_MCP_READONLY`, and refused without `"confirm": true`
//! under `XPST_MCP_REQUIRE_CONFIRM`. Every mutating call in the fixture is a
//! refusal — nothing here posts, uploads or mutates.
//!
//! Regenerate the fixture with:
//!
//! ```text
//! PYTHONPATH=src XPST_PYTHON=<venv>/bin/python python xtask/scripts/capture_mcp_stdio.py
//! ```

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::{json, Value};

const FIXTURE: &str = include_str!("fixtures/mcp_stdio.json");

/// The dead loopback base a `dead_endpoints` row pins every provider host to.
///
/// Port 1 is `tcpmux`, which nothing on a build runner listens on, so a connect
/// is refused immediately and identically everywhere — no packet leaves the
/// machine and no DNS lookup happens. The capture script pins the same value
/// (`DEAD_ENDPOINT` in `xtask/scripts/capture_mcp_stdio.py`), and a row's seeded
/// token document names it as its `token_uri` through the `<DEAD_ENDPOINT>`
/// token, so the environment and the fixture cannot disagree.
const DEAD_ENDPOINT: &str = "http://127.0.0.1:1";

/// The fixture's scenario count. A loop over an emptied array asserts nothing.
const EXPECTED_SCENARIOS: usize = 18;

/// The state file every scenario starts from, byte-identical to `STATE` in the
/// capture script. It carries two recorded failures so `xpst_activity` answers a
/// populated document rather than an empty one.
const STATE: &str = r#"{"version": 2, "posted_videos": {"vid-parity": {"source_url": "https://example.invalid/vid-parity", "last_attempt": "2026-11-20T10:00:00+00:00", "errors": {"youtube": {"error": "quota exceeded", "retryable": true, "timestamp": "2026-11-20T10:00:00+00:00"}, "x": {"error": "rate limited", "retryable": false, "timestamp": "2026-11-19T09:00:00+00:00"}}}, "vid-other": {"source_url": "https://example.invalid/vid-other", "errors": {"youtube": {"error": "", "retryable": null}}}}, "health": {"total_processed": 2, "platforms": {}}}"#;

/// The helper scripts the readiness and security checks probe, byte-identical
/// to `HELPER_SCRIPTS` in the capture script. Pinned so `ffmpeg_available` and
/// the helper rows are the fixture's, not the machine's.
/// The folders the Python server's startup creates before the first tool call
/// (`credentials/`, `backups/`). Seeded so the readiness `directories` row is
/// the same document on both engines.
const SEED_DIRS: [&str; 2] = ["credentials", "backups"];

/// `bin/ffmpeg` answers BOTH questions the fixture asks of it: `readiness` reads
/// the version banner off stdout, and `xpst_preflight`'s loudness pass reads the
/// `loudnorm` JSON block off stderr. `bin/ffprobe` prints a fixed probe document
/// so every media row is a property of the fixture, not of the host's codecs.
const HELPER_SCRIPTS: [(&str, &str); 3] = [
    (
        "bin/ffmpeg",
        "#!/bin/sh\necho \"ffmpeg version 9.9.9-test Copyright (c) the xPST parity fixture\"\ncat >&2 <<'JSON'\n[Parsed_loudnorm_0 @ 0x1]\n{\n\t\"input_i\" : \"-13.50\",\n\t\"input_tp\" : \"-1.20\",\n\t\"input_lra\" : \"3.10\",\n\t\"input_thresh\" : \"-24.00\",\n\t\"output_i\" : \"-14.00\"\n}\nJSON\nexit 0\n",
    ),
    ("bin/yt-dlp", "#!/bin/sh\necho \"2026.01.01\"\n"),
    (
        "bin/ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"pix_fmt\":\"yuv420p\",\"width\":1080,\"height\":1920,\"avg_frame_rate\":\"30/1\",\"r_frame_rate\":\"30/1\",\"bit_rate\":\"2000000\",\"disposition\":{\"attached_pic\":0}},{\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"sample_rate\":\"44100\"}],\"format\":{\"duration\":\"12.5\",\"bit_rate\":\"2100000\",\"format_name\":\"mov,mp4,m4a,3gp,3g2,mj2\"}}\nJSON\n",
    ),
];

/// Plain files the fixture seeds beside the profile. `clip.mp4` is not a real
/// video: ffprobe is the stub above, so its bytes only have to exist.
const SEED_FILES: [(&str, &str); 1] = [(
    "clip.mp4",
    "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
)];

/// The knowledge workspace the KB tools read, byte-identical to
/// `KNOWLEDGE_AREAS` in the capture script. `_xpst_home()` is `XPST_HOME`, else
/// `~/.xpst`, and `HOME` is the scratch profile — so the workspace is
/// `<profile>/.xpst/knowledge/default`.
const KNOWLEDGE_AREAS: &str = r#"{
  "area-basics": {"id": "area-basics", "label": "Basics", "centroid": [], "nugget_ids": ["nug-1", "nug-2"], "order_index": 0},
  "area-advanced": {"id": "area-advanced", "label": "Advanced", "centroid": [], "nugget_ids": ["nug-3"], "order_index": 1}
}"#;

/// The cached transcript `xpst_transcript` finds by direct id.
const TRANSCRIPT: &str = r#"{"content_hash": "vid-parity", "text": "parity transcript body", "segments": [{"start": 0.0, "end": 1.5, "text": "parity"}, {"start": 1.5, "end": 3.0, "text": "fixture"}]}"#;

/// The follower snapshots, byte-identical to `FOLLOWER_SNAPSHOTS` in the
/// capture script. Written with explicit timestamps because
/// `record_followers()` stamps `now`.
const FOLLOWER_SNAPSHOTS: [(&str, i64, &str); 6] = [
    ("youtube", 1200, "2026-11-01T00:00:00+00:00"),
    ("youtube", 1240, "2026-11-08T00:00:00+00:00"),
    ("youtube", 1310, "2026-11-15T00:00:00+00:00"),
    ("x", 480, "2026-11-15T00:00:00+00:00"),
    ("instagram", 900, "2026-11-01T00:00:00+00:00"),
    ("instagram", 875, "2026-11-15T00:00:00+00:00"),
];

/// One seeded cross-post group:
/// `(content_hash, video_id, caption, source_url, created_at, platforms_json)`.
type SeededGroup = (
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    &'static str,
    &'static str,
);

/// One seeded metric snapshot:
/// `(platform, post_id, captured_at, views, likes, comments, shares)`.
type SeededSnapshot = (
    &'static str,
    &'static str,
    &'static str,
    i64,
    Option<i64>,
    i64,
    i64,
);

/// The cross-post groups, byte-identical to `CROSS_POST_GROUPS` in the capture
/// script. `created_at` is explicit because the read is
/// `ORDER BY created_at DESC` and `record_cross_post_group()` stamps `now`.
const CROSS_POST_GROUPS: [SeededGroup; 3] = [
    (
        "hash-parity-a",
        "vid-parity",
        Some("parity caption"),
        Some("https://example.invalid/vid-parity"),
        "2026-11-20T10:00:00+00:00",
        r#"[{"platform": "youtube", "post_id": "yt-1", "url": "https://example.invalid/yt-1"}, {"platform": "x", "post_id": "x-1", "url": "https://example.invalid/x-1"}]"#,
    ),
    (
        "hash-parity-b",
        "vid-other",
        None,
        None,
        "2026-11-19T10:00:00+00:00",
        r#"[{"platform": "youtube", "post_id": "yt-2", "url": "https://example.invalid/yt-2"}, {"platform": "instagram", "post_id": "ig-2", "url": "https://example.invalid/ig-2"}]"#,
    ),
    (
        "hash-parity-c",
        "vid-zero",
        Some("zero views"),
        Some("https://example.invalid/vid-zero"),
        "2026-11-18T10:00:00+00:00",
        r#"[{"platform": "x", "post_id": "x-3", "url": "https://example.invalid/x-3"}, {"platform": "threads", "post_id": "th-4", "url": "https://example.invalid/th-4"}]"#,
    ),
];

/// `(platform, post_id, captured_at, views, likes, comments, shares)`,
/// byte-identical to `METRIC_SNAPSHOTS` in the capture script. `yt-1` carries
/// two snapshots so "the LAST one wins" is pinned rather than assumed.
const METRIC_SNAPSHOTS: [SeededSnapshot; 6] = [
    (
        "youtube",
        "yt-1",
        "2026-11-10T00:00:00+00:00",
        900,
        Some(40),
        8,
        4,
    ),
    (
        "youtube",
        "yt-1",
        "2026-11-20T00:00:00+00:00",
        1000,
        Some(50),
        10,
        5,
    ),
    (
        "x",
        "x-1",
        "2026-11-20T00:00:00+00:00",
        2000,
        Some(40),
        20,
        10,
    ),
    // A hidden like: `likes` stays NULL, which is "not reported", not zero.
    (
        "youtube",
        "yt-2",
        "2026-11-19T00:00:00+00:00",
        500,
        None,
        5,
        2,
    ),
    (
        "instagram",
        "ig-2",
        "2026-11-19T00:00:00+00:00",
        800,
        Some(20),
        4,
        1,
    ),
    // Zero views with every metric reported: the per-platform rate is `0`.
    ("x", "x-3", "2026-11-18T00:00:00+00:00", 0, Some(0), 0, 0),
];

struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Server {
    fn start(binary: &str, argv: &[&str], config_dir: &Path, env: &Value) -> Self {
        let mut command = Command::new(binary);
        command
            .args(argv)
            .env("XPST_CONFIG_DIR", config_dir)
            .env("HOME", config_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Inherited `XPST_*` overrides would make the guards a property of the
        // developer's shell instead of of the fixture.
        for (name, _) in std::env::vars() {
            if name.starts_with("XPST_") {
                command.env_remove(&name);
            }
        }
        command
            .env("XPST_CONFIG_DIR", config_dir)
            .env("HOME", config_dir);
        if let Some(env) = env.as_object() {
            for (name, value) in env {
                command.env(name, value.as_str().unwrap_or_default());
            }
        }

        let mut child = command.spawn().expect("spawn the MCP server");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
        }
    }

    fn send(&mut self, message: Value) {
        let mut text = serde_json::to_string(&message).expect("serialise request");
        text.push('\n');
        self.stdin
            .write_all(text.as_bytes())
            .expect("write request to the server");
        self.stdin.flush().expect("flush");
    }

    fn receive(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(20))
            .expect("the server answered within 20s");
        serde_json::from_str(&line)
            .unwrap_or_else(|err| panic!("bad JSON from server: {err}: {line}"))
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self.receive();
            if message.get("id") == Some(&json!(id)) {
                return message;
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_xpst")
}

fn profile(name: &str, scenario: &Value) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("mcp-stdio-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch profile");
    std::fs::write(dir.join("state.json"), STATE).expect("seed state");
    for name in SEED_DIRS {
        std::fs::create_dir_all(dir.join(name)).expect("seed dir");
    }
    for (name, body) in HELPER_SCRIPTS {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().expect("helper parent")).expect("helper dir");
        std::fs::write(&path, body).expect("seed helper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
        }
    }
    for (name, body) in SEED_FILES {
        std::fs::write(dir.join(name), body).expect("seed file");
    }
    // Scenario-specific seed files (the `mutations` queue, the `analytics`
    // state, the `writers` config, the `auth_status` credentials), byte-identical
    // to the capture script's `seed` block. `<PROFILE>` is the one substitution:
    // a config that must name an absolute credential path cannot carry this
    // run's scratch directory. `<DEAD_ENDPOINT>` is the other: a seeded token
    // document names the refused loopback base as its `token_uri`, so the
    // refresh Python attempts never leaves the machine.
    if let Some(files) = scenario.get("seed").and_then(Value::as_object) {
        for (name, body) in files {
            let target = dir.join(name);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).expect("seed directory");
            }
            std::fs::write(
                target,
                body.as_str()
                    .unwrap_or_default()
                    .replace("<PROFILE>", &dir.display().to_string())
                    .replace("<DEAD_ENDPOINT>", DEAD_ENDPOINT),
            )
            .expect("seed scenario file");
        }
    }
    // The encrypted store the `writers` scenario disconnects from, written
    // through the same `CredentialStore` the capture script uses.
    if let Some(entries) = scenario.get("credentials").and_then(Value::as_object) {
        let store = xpst_auth::credentials::CredentialStore::new(&dir);
        for (key, value) in entries {
            store
                .store(key, value.as_str().unwrap_or_default())
                .expect("seed credential");
        }
    }
    // Plain files beside the profile (`credentials/`, `sessions/`).
    if let Some(files) = scenario.get("files").and_then(Value::as_array) {
        for name in files {
            let path = dir.join(name.as_str().unwrap_or_default());
            std::fs::create_dir_all(path.parent().expect("file parent")).expect("seed dir");
            std::fs::write(&path, "parity").expect("seed file");
        }
    }
    // A scenario that seeds `state.json` REPLACES the shared document, exactly
    // as the capture script does: the shared `STATE` is written above (every
    // scenario needs *a* state), so a scenario-specific one has to win. Without
    // this the `batch_run_outside_the_window` row's two backfill records were
    // silently replaced by the shared two and `xpst_backfill` selected nothing.
    if let Some(state) = scenario
        .get("seed")
        .and_then(|seed| seed.get("state.json"))
        .and_then(Value::as_str)
    {
        std::fs::write(
            dir.join("state.json"),
            state
                .replace("<PROFILE>", &dir.display().to_string())
                .replace("<DEAD_ENDPOINT>", DEAD_ENDPOINT),
        )
        .expect("seed scenario state");
    }

    // The knowledge workspace (`~/.xpst/knowledge/default`, since HOME is the
    // profile) and its transcripts.
    let workspace = dir.join(".xpst").join("knowledge").join("default");
    std::fs::create_dir_all(workspace.join("transcripts")).expect("workspace");
    std::fs::write(workspace.join("areas.json"), KNOWLEDGE_AREAS).expect("seed areas");
    std::fs::write(
        workspace.join("transcripts").join("vid-parity.json"),
        TRANSCRIPT,
    )
    .expect("seed transcript");

    // The follower ledger. The schema is the engine's (`Store::open` applies
    // it), so only the rows are seeded here.
    let store = xpst_store::Store::open(dir.join("analytics.db")).expect("open ledger");
    for (platform, count, captured_at) in FOLLOWER_SNAPSHOTS {
        store
            .record_followers(platform, count, captured_at)
            .expect("seed follower");
    }
    // The metric ledger. The fixture records the exact rows each scenario
    // starts from (`snapshots`), so the Rust ledger is the Python ledger; a
    // scenario without its own rows falls back to the shared set.
    let snapshots = scenario
        .get("snapshots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_else(|| {
            METRIC_SNAPSHOTS
                .iter()
                .map(
                    |(platform, post_id, captured_at, views, likes, comments, shares)| {
                        json!([
                            platform,
                            post_id,
                            captured_at,
                            views,
                            likes,
                            comments,
                            shares
                        ])
                    },
                )
                .collect()
        });
    for row in &snapshots {
        let row = row.as_array().expect("snapshot row");
        let text = |index: usize| row[index].as_str().map(str::to_string);
        let mut snapshot = xpst_store::NewSnapshot::new(
            text(0).expect("platform"),
            text(1).expect("post_id"),
            text(2).expect("captured_at"),
        )
        .metrics(xpst_store::Metrics {
            views: row[3].as_i64(),
            likes: row[4].as_i64(),
            comments: row[5].as_i64(),
            shares: row[6].as_i64(),
            ..xpst_store::Metrics::default()
        });
        if let Some(status) = row.get(7).and_then(Value::as_str) {
            snapshot = snapshot.status(xpst_store::CollectionStatus::parse(status));
        }
        if let Some(extra) = row.get(8).and_then(Value::as_str) {
            snapshot = snapshot.extra_json(extra);
        }
        store
            .record_snapshots(&[snapshot])
            .expect("seed metric snapshot");
    }
    // The persisted collection ledger `_collection_status` reads.
    for run in scenario
        .get("collection_runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let run = run.as_array().expect("collection run");
        let text = |index: usize| run[index].as_str().map(str::to_string);
        let mut entry = xpst_store::NewCollectionRun::new(
            text(0).expect("platform"),
            text(1).expect("captured_at"),
            xpst_store::CollectionStatus::parse(&text(2).expect("status")),
        );
        entry.error = text(3);
        entry.reason = text(4);
        entry.detail = text(5);
        entry.attempted = run[6].as_i64();
        entry.failures = run[7].as_i64();
        entry.requested = run[8].as_i64();
        entry.collected = run[9].as_i64();
        store
            .record_collection_runs(&[entry])
            .expect("seed collection run");
    }
    for (content_hash, video_id, caption, source_url, created_at, platforms_json) in
        CROSS_POST_GROUPS
    {
        store
            .record_cross_post_group(&xpst_store::CrossPostGroup {
                content_hash: content_hash.to_string(),
                video_id: video_id.to_string(),
                caption: caption.map(str::to_string),
                source_url: source_url.map(str::to_string),
                created_at: created_at.to_string(),
                platforms_json: platforms_json.to_string(),
            })
            .expect("seed cross-post group");
    }

    dir
}

/// The readiness rows whose value is a property of the interpreter, not of the
/// engine. Masked exactly the way `capture_mcp_stdio.py` masks them, so the
/// comparison stays a byte comparison of the whole document.
fn mask_checks(text: &str, ids: &[&str]) -> String {
    let mut payload: Value = serde_json::from_str(text).expect("the body is JSON");
    if let Some(checks) = payload
        .get_mut("readiness")
        .and_then(|readiness| readiness.get_mut("checks"))
        .and_then(Value::as_array_mut)
    {
        for check in checks {
            let id = check.get("id").and_then(Value::as_str).unwrap_or_default();
            if ids.contains(&id) {
                check["message"] = json!("<ENV>");
                check["details"] = json!("<ENV>");
            }
        }
    }
    xpst_config::python_style_json_compact(&payload).expect("render the masked body")
}

/// Top-level payload keys whose value is the wall clock, replaced with a fixed
/// marker exactly the way `capture_mcp_stdio.py` replaces them. `xpst_chat`
/// stamps `checked_at` on every call, so the key cannot be byte-compared.
fn mask_fields(text: &str, fields: &[&str]) -> String {
    let mut payload: Value = serde_json::from_str(text).expect("the body is JSON");
    if let Some(map) = payload.as_object_mut() {
        for field in fields {
            if map.contains_key(*field) {
                map.insert((*field).to_string(), json!("<CLOCK>"));
            }
        }
    }
    xpst_config::python_style_json_compact(&payload).expect("render the masked body")
}

/// Keys whose value is a clock reading or a random identifier, replaced at any
/// depth exactly the way `capture_mcp_stdio.py` replaces them. The setup
/// transaction stamps `created_at`/`updated_at`/`started_at`/`completed_at`/
/// `verified_at` and mints a fresh v4 `transaction_id`, so none of them can be
/// byte-compared. `xpst_analytics` reports `staleness_hours` as a float measured
/// from the wall clock, so a non-string is masked too. A `null` is left alone:
/// "never stamped" is still compared.
fn mask_keys(text: &str, keys: &[&str]) -> String {
    fn walk(value: &mut Value, keys: &[&str]) {
        match value {
            Value::Object(map) => {
                for (key, item) in map.iter_mut() {
                    if keys.contains(&key.as_str()) && !item.is_null() {
                        *item = json!("<CLOCK>");
                    } else {
                        walk(item, keys);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| walk(item, keys)),
            _ => {}
        }
    }
    let Ok(mut payload) = serde_json::from_str::<Value>(text) else {
        // A handler that raised serves `Error: <sentence>`, not JSON; there is
        // nothing to mask in it.
        return text.to_string();
    };
    walk(&mut payload, keys);
    xpst_config::python_style_json_compact(&payload).expect("render the masked body")
}

/// Replace `<PROFILE>` in every string of a recorded value.
///
/// The fixture records a media path as `<PROFILE>/clip.mp4` so it is
/// machine-independent; this run's profile is a different directory.
fn substitute(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => json!(text.replace("<PROFILE>", root)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| substitute(item, root)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), substitute(item, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The inverse of `substitute`, plus the fragment scrub the capture applies.
///
/// `xpst_suggest_caption` passes `video_path` as the transcript TEXT, and the
/// caption generator splits that text on `[.!?]`. A path under a dotted home
/// directory therefore reaches the payload as fragments of itself rather than
/// as one string, so replacing only the whole path would leave the scratch
/// directory's name in the body. `capture_mcp_stdio.py::scrub_profile` does
/// exactly this on the Python side, so the comparison stays a byte comparison
/// of the whole document.
fn scrub_profile(text: &str, root: &str) -> String {
    let mut text = text.replace(root, "<PROFILE>");
    let mut fragments: Vec<&str> = root
        .split(['.', '!', '?'])
        .filter(|part| part.trim().chars().count() > 10)
        .collect();
    // Longest first, so a fragment that contains another is replaced whole.
    fragments.sort_by_key(|fragment| std::cmp::Reverse(fragment.len()));
    for fragment in fragments {
        text = text.replace(fragment, "<PROFILE-FRAGMENT>");
    }
    text
}

/// FNV-1a 64-bit, the same digest `capture_mcp_stdio.py` records.
fn fnv1a64(text: &str) -> String {
    let mut value: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        value ^= u64::from(*byte);
        value = value.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{value:016x}")
}

/// `json.dumps(tools, sort_keys=True)` — the digest's input.
fn sorted_json(value: &Value) -> String {
    let mut sorted = value.clone();
    xpst_core::json::sort_keys_recursive(&mut sorted);
    xpst_config::python_style_json_compact(&sorted).expect("render tools")
}

fn scenarios() -> Vec<Value> {
    let document: Value = serde_json::from_str(FIXTURE).expect("fixture is valid JSON");
    let scenarios = document["scenarios"]
        .as_array()
        .expect("fixture has a scenarios array")
        .clone();
    assert_eq!(
        scenarios.len(),
        EXPECTED_SCENARIOS,
        "the fixture holds {} scenarios, not {EXPECTED_SCENARIOS}: the capture wrote an empty \
         or partial collection",
        scenarios.len()
    );
    scenarios
}

#[test]
fn the_rust_server_speaks_the_python_wire() {
    for scenario in scenarios() {
        let name = scenario["name"].as_str().expect("scenario name");
        let dir = profile(name, &scenario);
        let root = dir.display().to_string();
        // A `dead_endpoints` row records the refused loopback base verbatim, so
        // the replay must pin exactly the value this test's constant names — a
        // capture that drifted to another port would otherwise replay against a
        // host that answers.
        if scenario
            .get("dead_endpoints")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            for host in [
                "XPST_GRAPH_API_BASE",
                "XPST_YOUTUBE_API_BASE",
                "XPST_BLUESKY_SERVICE",
                "XPST_X_API_BASE",
            ] {
                assert_eq!(
                    scenario["env"][host].as_str(),
                    Some(DEAD_ENDPOINT),
                    "scenario `{name}`: {host} is not the dead endpoint this test pins"
                );
            }
        }
        // The fixture records the helper paths as `<PROFILE>/bin/...`; this
        // run's profile is a different directory.
        let mut env = scenario["env"].clone();
        if let Some(map) = env.as_object_mut() {
            for value in map.values_mut() {
                if let Some(text) = value.as_str() {
                    *value = json!(text.replace("<PROFILE>", &root));
                }
            }
        }
        // A row whose probe SENDS a request points its endpoint at a loopback
        // port that is BOUND but never listening: the probe gets an immediate
        // ECONNREFUSED — a `network` verdict, the same on every runner, and no
        // packet leaves the machine. (A listening socket would accept and then
        // hang until the 90 s probe ceiling.) The port is the socket's, so it
        // is injected here rather than recorded.
        let _refuser = scenario
            .get("network_probe")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .then(|| {
                let socket = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback socket");
                let port = socket.local_addr().expect("socket address").port();
                // Drop the listener half so a connect is refused, not queued.
                drop(socket);
                if let Some(map) = env.as_object_mut() {
                    map.insert(
                        "XPST_YOUTUBE_API_BASE".to_string(),
                        json!(format!("http://127.0.0.1:{port}")),
                    );
                }
                port
            });
        let mut server = Server::start(binary(), &["mcp", "start"], &dir, &env);

        for step in scenario["steps"].as_array().expect("steps") {
            let id = step["id"].as_u64().expect("step id");
            let method = step["method"].as_str().expect("step method");
            match method {
                "initialize" => {
                    let response = server.request(
                        id,
                        "initialize",
                        json!({
                            "protocolVersion": "2024-11-05",
                            "capabilities": {},
                            "clientInfo": {"name": "xpst-parity-capture", "version": "0"},
                        }),
                    );
                    assert_eq!(
                        response["result"], step["result"],
                        "scenario `{name}`: initialize drifted"
                    );
                }
                "tools/list" => {
                    let response = server.request(id, "tools/list", json!({}));
                    let tools = response["result"]["tools"].as_array().expect("tools");
                    assert_eq!(
                        tools.len() as u64,
                        step["count"].as_u64().expect("count"),
                        "scenario `{name}`: tool count drifted"
                    );
                    let names: Vec<&str> = tools
                        .iter()
                        .map(|tool| tool["name"].as_str().unwrap_or_default())
                        .collect();
                    let expected: Vec<&str> = step["names"]
                        .as_array()
                        .expect("names")
                        .iter()
                        .map(|name| name.as_str().unwrap_or_default())
                        .collect();
                    assert_eq!(names, expected, "scenario `{name}`: tool order drifted");
                    assert_eq!(
                        fnv1a64(&sorted_json(&Value::Array(tools.clone()))),
                        step["digest"].as_str().expect("digest"),
                        "scenario `{name}`: the tool definitions drifted from the Python registry"
                    );
                }
                "tools/call" => {
                    let tool = step["tool"].as_str().expect("tool");
                    let arguments = substitute(&step["arguments"], &root);
                    let response = server.request(
                        id,
                        "tools/call",
                        json!({"name": tool, "arguments": arguments}),
                    );
                    let result = &response["result"];
                    assert_eq!(
                        result["isError"].as_bool().unwrap_or(false),
                        step["is_error"].as_bool().expect("is_error"),
                        "scenario `{name}`: {tool} error verdict drifted"
                    );
                    let mut text = scrub_profile(
                        result["content"][0]["text"].as_str().unwrap_or_default(),
                        &root,
                    );
                    // The renderer is a property of the tool (`indent=2` vs
                    // compact), and a masked body is re-rendered for the
                    // comparison — so pin the shape on the raw text first.
                    assert_eq!(
                        text.contains('\n'),
                        step["multiline"].as_bool().expect("multiline"),
                        "scenario `{name}`: {tool} renderer drifted (multi-line vs compact)"
                    );
                    let clock: Vec<&str> = step["mask_fields"]
                        .as_array()
                        .map(|fields| fields.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if !clock.is_empty() {
                        text = mask_fields(&text, &clock);
                    }
                    let mask: Vec<&str> = step["mask_checks"]
                        .as_array()
                        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if !mask.is_empty() {
                        text = mask_checks(&text, &mask);
                    }
                    let clock_keys: Vec<&str> = step["mask_keys"]
                        .as_array()
                        .map(|keys| keys.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if !clock_keys.is_empty() {
                        text = mask_keys(&text, &clock_keys);
                    }
                    let any_depth: Vec<&str> = step["mask_keys_any_depth"]
                        .as_array()
                        .map(|keys| keys.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if !any_depth.is_empty() {
                        text = mask_keys(&text, &any_depth);
                    }
                    // A scenario-specific mask, applied after the tool-wide one
                    // (the same tool serves a different document on a different
                    // profile).
                    let scenario_any_depth: Vec<&str> = step["scenario_mask_keys_any_depth"]
                        .as_array()
                        .map(|keys| keys.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if !scenario_any_depth.is_empty() {
                        text = mask_keys(&text, &scenario_any_depth);
                    }
                    assert_eq!(
                        text,
                        step["text"].as_str().expect("text"),
                        "scenario `{name}`: {tool} body drifted"
                    );
                }
                other => panic!("scenario `{name}`: unknown step method {other}"),
            }
        }

        // A writer's real effect is the FILE, not the payload: both tools answer
        // a success document whether or not they wrote anything, so the bytes
        // are what prove the write happened and matched the shipped engine.
        if let Some(expected) = scenario["config_yaml_after"].as_str() {
            let written = std::fs::read_to_string(dir.join("config.yaml"))
                .expect("the scenario wrote a config");
            assert_eq!(
                scrub_profile(&written, &root),
                expected,
                "scenario `{name}`: the written config.yaml drifted"
            );
        }
        // …and the same for a batch tool's `state.json`: the shipped
        // `post_manual`/`post_text` end with `self.state.save()`, so a batch
        // attempt materialises the document even when the anti-bot gate refused
        // every destination. The MCP fixture had no file assertion at all, which
        // is how a server that wrote nothing passed.
        if let Some(expected) = scenario["state_json_after"].as_str() {
            let written = std::fs::read_to_string(dir.join("state.json"))
                .expect("the scenario wrote a state.json");
            let written = scrub_profile(&written, &root);
            // The same six keys the capture masks: the three health clocks and
            // the three stamps a batch attempt writes onto the record it
            // created (`downloaded_at`, `last_attempt`, and each failure
            // entry's `timestamp`). Masking fewer made the fixture
            // un-recapturable; masking more would stop comparing a fact.
            let written = mask_keys(
                &written,
                &[
                    "last_check",
                    "last_wake_check",
                    "last_error_at",
                    "downloaded_at",
                    "last_attempt",
                    "timestamp",
                ],
            );
            let expected = mask_keys(
                expected,
                &[
                    "last_check",
                    "last_wake_check",
                    "last_error_at",
                    "downloaded_at",
                    "last_attempt",
                    "timestamp",
                ],
            );
            assert_eq!(
                written, expected,
                "scenario `{name}`: the written state.json drifted"
            );
        }
    }
}

/// The URL half of the argument-shape guard, on the wire: a blocked `source`
/// answers `Blocked: …` and an allowed one reaches the handler.
///
/// **Rust-only, deliberately.** The blocked half is byte-compared against the
/// Python capture in `the_rust_server_speaks_the_python_wire` (the `mutations`
/// scenario carries nine `kb_add`/`xpst_backfill` rows). The allowed half cannot
/// be captured: Python's `kb_add` would really fetch the URL through yt-dlp, and
/// the capture must not touch the network. So this test drives the Rust server
/// alone and asserts the allowed URL reaches the *stub* — the body is
/// `kb_add is not implemented yet: …`, not `Blocked: …`. That is exactly what
/// "the guard let it through to dispatch" looks like while `kb_add` is unported,
/// and it is the assertion that would catch a guard that refused everything.
#[test]
fn an_allowed_url_reaches_the_handler() {
    let dir = profile("url-guard", &json!({}));
    let mut server = Server::start(
        binary(),
        &["mcp", "start"],
        &dir,
        &json!({"XPST_MCP_ALLOW_MUTATIONS": "1"}),
    );
    server.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "url-guard", "version": "0"},
        }),
    );

    let blocked = server.request(
        2,
        "tools/call",
        json!({"name": "kb_add", "arguments": {"source": "http://127.0.0.1:8080/x"}}),
    );
    assert_eq!(blocked["result"]["isError"], json!(true));
    assert_eq!(
        blocked["result"]["content"][0]["text"],
        json!(
            "Blocked: kb_add argument 'source' was refused — Host resolves to a non-public \
             address and was refused: 127.0.0.1. Media paths must live inside the xPST config \
             dir or a user media folder (override with XPST_MEDIA_ROOTS); URLs must be public \
             http(s)."
        )
    );

    // A literal public address: no DNS, so this is offline and deterministic.
    let allowed = server.request(
        3,
        "tools/call",
        json!({"name": "kb_add", "arguments": {"source": "http://1.1.1.1/clip.mp4"}}),
    );
    assert_eq!(allowed["result"]["isError"], json!(true));
    let body = allowed["result"]["content"][0]["text"]
        .as_str()
        .expect("a text body");
    assert!(
        !body.starts_with("Blocked:"),
        "the guard refused an allowed URL: {body}"
    );
    assert_eq!(
        body,
        "kb_add is not implemented yet: ingests into the knowledge store, which is not ported"
    );
}

/// The CLI's `auth status --json` document and the MCP tool's body are the same
/// document for the same profile, byte for byte.
///
/// This is the guard the two surfaces exist for. `xpst_auth_status` and
/// `xpst auth status --json` are served from ONE builder
/// (`xpst_surface::auth_status::build`) and ONE probe composition root
/// (`xpst_surface::auth_status::live_probe`), so a change that gives either
/// surface its own probe, its own credential facts or its own renderer shows up
/// here as a byte difference instead of as two documents that quietly disagree.
///
/// **What is compared.** The whole document, after the deltas the SHIPPED
/// engine has between the two surfaces are removed *by name* — each one is
/// asserted to be present first, so a new delta cannot hide behind the
/// normalisation:
///
/// | delta | CLI | tool |
/// |---|---|---|
/// | `providers` alias of `platforms` | yes | no |
/// | `roles` vocabulary | yes | no |
/// | per-platform `credentials_stored` | yes | no |
/// | per-platform `auto_reply` (messenger) | no | yes |
/// | `rumble` platform | no | yes |
/// | credential-store label | `File Storage (fallback)` | `File Storage (encrypted fallback)` |
/// | platform order | `CLI_PLATFORM_ORDER` | `PLATFORM_ORDER` + the rest |
/// | per-platform key order | `credentials_stored`, `quota_remaining` first | `quota_remaining` (and `auto_reply`) last |
///
/// Every one of those is reproduced from the shipped Python (measured: the
/// Python CLI and the Python MCP server differ in exactly this set on the same
/// profile), so they are the contract, not drift. Everything else — every
/// platform entry, every badge, the watchdog, the summary line — must be
/// identical.
///
/// **The profile is bare on purpose.** No credential, no config section: the
/// probe answers every provider offline, so the test opens no socket and is
/// deterministic on a runner with no network. The credentialed shapes are
/// covered by the `auth_status*` scenarios in `the_rust_server_speaks_the_python_wire`.
///
/// **The CLI runs twice, and the reason is measured, not assumed.** The tool's
/// handler builds `QuotaManager(config.config_dir)` WITH the config, so it
/// converges `quotas.json` to `config.rate_limits` and persists it (six rows:
/// threads and facebook gain a number). `xpst auth status` builds the same
/// manager WITHOUT the config, so it reads the ledger as it stands — on a fresh
/// profile that is the four default rows, and threads/facebook answer `null`.
/// The first CLI run therefore reports a different document than the tool; the
/// second reads the ledger the tool converged and is the one compared. Comparing
/// run #1 would pin a startup-order artifact instead of the report.
///
/// The convergence is pinned below (`the_tool_converges_the_quota_ledger_the_cli_reads`)
/// so this test cannot pass by the two surfaces happening to agree on a profile
/// where nothing was converged.
#[test]
fn the_cli_and_the_mcp_tool_serve_the_same_document() {
    let dir = profile("cli-vs-mcp", &json!({}));
    let root = dir.display().to_string();
    let env = json!({
        "XPST_FFMPEG_PATH": format!("{root}/bin/ffmpeg"),
        "XPST_FFPROBE_PATH": format!("{root}/bin/ffprobe"),
        "XPST_YTDLP_PATH": format!("{root}/bin/yt-dlp"),
    });

    let cli_document = |dir: &Path, env: &Value| -> Value {
        let mut command = Command::new(binary());
        command
            .args(["auth", "status", "--json"])
            .env("XPST_CONFIG_DIR", dir)
            .env("HOME", dir)
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .env("PYTHONHASHSEED", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        for (name, _) in std::env::vars() {
            if name.starts_with("XPST_") {
                command.env_remove(&name);
            }
        }
        command.env("XPST_CONFIG_DIR", dir).env("HOME", dir);
        for (name, value) in env.as_object().expect("env object") {
            command.env(name, value.as_str().unwrap_or_default());
        }
        let output = command.output().expect("the CLI runs");
        assert_eq!(
            output.status.code(),
            Some(0),
            "`auth status --json` exits 0 whenever it produced its payload"
        );
        serde_json::from_slice(&output.stdout).expect("the CLI serves JSON")
    };

    // Run #1 materializes the first-run config; the MCP server reads that file.
    let _first = cli_document(&dir, &env);

    // The tool, over real stdio framing.
    let mut server = Server::start(binary(), &["mcp", "start"], &dir, &env);
    server.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "cli-vs-mcp", "version": "0"},
        }),
    );
    let response = server.request(
        2,
        "tools/call",
        json!({"name": "xpst_auth_status", "arguments": {}}),
    );
    let result = &response["result"];
    assert!(
        !result["isError"].as_bool().unwrap_or(false),
        "xpst_auth_status answered an error: {}",
        result["content"][0]["text"].as_str().unwrap_or_default()
    );
    let body = result["content"][0]["text"].as_str().expect("a text body");
    let mcp: Value = serde_json::from_str(body).expect("the tool serves JSON");

    // Run #2 reads the ledger the tool converged.
    let cli = cli_document(&dir, &env);

    // ---- the shipped per-surface deltas, removed by name -------------------
    let mut cli = cli;
    let mut mcp = mcp;
    let cli_map = cli.as_object_mut().expect("the CLI document is an object");
    assert!(
        cli_map.shift_remove("providers").is_some(),
        "the CLI document lost its `providers` alias"
    );
    assert!(
        cli_map.shift_remove("roles").is_some(),
        "the CLI document lost its `roles` vocabulary"
    );
    assert_eq!(
        cli_map["credential_storage"],
        json!("File Storage (fallback)"),
        "the CLI's credential-store label drifted"
    );
    cli_map.insert("credential_storage".to_string(), json!("<STORE>"));

    let mcp_map = mcp.as_object_mut().expect("the tool document is an object");
    assert_eq!(
        mcp_map["credential_storage"],
        json!("File Storage (encrypted fallback)"),
        "the tool's credential-store label drifted"
    );
    mcp_map.insert("credential_storage".to_string(), json!("<STORE>"));

    // The top-level tail is ordered per surface too: the CLI appends the
    // watchdog FIRST and then stamps `checked_at`/`checked_at_iso`, while the
    // tool stamps first and appends the watchdog last (`_show_auth_status` vs
    // `_handle_auth_status`). Pin both, then compare as a set.
    let cli_keys: Vec<String> = cli_map.keys().cloned().collect();
    assert_eq!(
        cli_keys,
        [
            "credential_storage",
            "stored_credentials",
            "platforms",
            "badges",
            "credential_health",
            "checked_at",
            "checked_at_iso"
        ],
        "the CLI's top-level key order drifted from `_show_auth_status`"
    );
    let mcp_keys: Vec<String> = mcp_map.keys().cloned().collect();
    assert_eq!(
        mcp_keys,
        [
            "credential_storage",
            "stored_credentials",
            "platforms",
            "badges",
            "checked_at",
            "checked_at_iso",
            "credential_health"
        ],
        "the tool's top-level key order drifted from `_handle_auth_status`"
    );

    // The CLI's platform order is its own hardcoded list; the tool's is
    // `token_state.PLATFORM_ORDER` plus whatever else the collector produced.
    // Pin both orders, then compare the entries as a set.
    let cli_order: Vec<String> = cli_map["platforms"]
        .as_object()
        .expect("CLI platforms")
        .keys()
        .cloned()
        .collect();
    let mcp_order: Vec<String> = mcp_map["platforms"]
        .as_object()
        .expect("tool platforms")
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        cli_order,
        [
            "youtube",
            "x",
            "instagram",
            "tiktok",
            "threads",
            "facebook",
            "messenger",
            "bluesky",
            "local"
        ],
        "the CLI's platform order drifted from `_show_auth_status`'s hardcoded list"
    );
    assert_eq!(
        mcp_order,
        [
            "youtube",
            "x",
            "instagram",
            "bluesky",
            "tiktok",
            "threads",
            "facebook",
            "messenger",
            "rumble",
            "local"
        ],
        "the tool's platform order drifted from `token_state.PLATFORM_ORDER`"
    );

    // The CLI's `credentials_stored` column, and the tool's `auto_reply` and
    // `rumble` row, are the only per-platform deltas. The CLI PREPENDS its two
    // columns (`credentials_stored`, `quota_remaining`) and the tool APPENDS
    // `quota_remaining` (and `auto_reply`), so the key order is a per-surface
    // property too — pinned here, then compared as a key-sorted map.
    let cli_platforms = cli_map["platforms"].as_object_mut().expect("CLI platforms");
    for (name, entry) in cli_platforms.iter_mut() {
        let entry = entry.as_object_mut().expect("a platform entry");
        let keys: Vec<&str> = entry.keys().map(String::as_str).collect();
        assert_eq!(
            keys.get(..2),
            Some(["credentials_stored", "quota_remaining"].as_slice()),
            "the CLI's `{name}` entry no longer leads with its two columns"
        );
        assert!(
            entry.shift_remove("credentials_stored").is_some(),
            "the CLI's `{name}` entry lost `credentials_stored`"
        );
    }
    let mcp_platforms = mcp_map["platforms"]
        .as_object_mut()
        .expect("tool platforms");
    assert!(
        mcp_platforms.shift_remove("rumble").is_some(),
        "the tool's document lost its `rumble` row"
    );
    for (name, entry) in mcp_platforms.iter_mut() {
        let entry = entry.as_object_mut().expect("a platform entry");
        let keys: Vec<String> = entry.keys().cloned().collect();
        let tail: &[&str] = if name == "messenger" {
            assert!(
                entry.shift_remove("auto_reply").is_some(),
                "the tool's `messenger` entry lost `auto_reply`"
            );
            &["quota_remaining", "auto_reply"]
        } else {
            assert!(
                !entry.contains_key("auto_reply"),
                "the tool's `{name}` entry grew an `auto_reply`"
            );
            &["quota_remaining"]
        };
        let tail_start = keys.len() - tail.len();
        let actual: Vec<&str> = keys[tail_start..].iter().map(String::as_str).collect();
        assert_eq!(
            actual, tail,
            "the tool's `{name}` entry no longer ends with its own columns"
        );
    }

    // From here the comparison is a SET comparison: each platform entry is
    // rebuilt with sorted keys, so a key-order delta cannot masquerade as a
    // value delta (and vice versa).
    let sort_entry_keys = |document: &mut Value| {
        let platforms = document["platforms"].as_object_mut().expect("platforms");
        for entry in platforms.values_mut() {
            let map = entry.as_object_mut().expect("a platform entry");
            let mut sorted: Vec<(String, Value)> =
                map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            map.clear();
            for (key, value) in sorted {
                map.insert(key, value);
            }
        }
    };
    sort_entry_keys(&mut cli);
    sort_entry_keys(&mut mcp);

    // The watchdog is built from the ordered platform map, so its `entries`
    // and bucket lists follow each surface's order and the tool's list carries
    // Rumble. Sort both by platform and drop the Rumble row from the tool's.
    let canonical = |document: &mut Value, drop_rumble: bool| {
        let health = document["credential_health"]
            .as_object_mut()
            .expect("the credential watchdog");
        for bucket in [
            "needs_attention",
            "unverifiable",
            "disabled_but_dead",
            "not_applicable",
            "ok",
            "entries",
        ] {
            let list = health[bucket].as_array_mut().expect("a watchdog bucket");
            if drop_rumble {
                list.retain(|entry| entry["platform"] != json!("rumble"));
            }
            list.sort_by_key(|entry| entry["platform"].as_str().unwrap_or_default().to_string());
        }
        // `badges` follows the platform order too.
        let badges = document["badges"].as_object_mut().expect("badges");
        let mut sorted: Vec<(String, Value)> =
            badges.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        badges.clear();
        for (key, value) in sorted {
            badges.insert(key, value);
        }
        // And `platforms` itself, so the comparison is a set comparison.
        let platforms = document["platforms"].as_object_mut().expect("platforms");
        let mut sorted: Vec<(String, Value)> = platforms
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        platforms.clear();
        for (key, value) in sorted {
            platforms.insert(key, value);
        }
    };
    canonical(&mut cli, false);
    canonical(&mut mcp, true);

    // The top-level key order was pinned above, before the per-platform
    // normalisation; from here the comparison is a set comparison, so sort the
    // top level too.
    for document in [&mut cli, &mut mcp] {
        let map = document.as_object_mut().expect("a document");
        let mut sorted: Vec<(String, Value)> =
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        map.clear();
        for (key, value) in sorted {
            map.insert(key, value);
        }
    }

    // The wall clock, at any depth. The keys stay in the document.
    const CLOCK: [&str; 7] = [
        "checked_at",
        "checked_at_iso",
        "check_age_seconds",
        "generated_at",
        "generated_at_iso",
        "expires_in_seconds",
        "days_left",
    ];
    let cli = mask_keys(&serde_json::to_string(&cli).expect("render"), &CLOCK);
    let mcp = mask_keys(&serde_json::to_string(&mcp).expect("render"), &CLOCK);
    assert_eq!(
        cli, mcp,
        "the CLI document and the MCP tool body are not the same document"
    );

    // A vacuous pass would be two empty documents: pin that the comparison
    // actually carried the report.
    let parsed: Value = serde_json::from_str(&cli).expect("masked document is JSON");
    let platforms = parsed["platforms"].as_object().expect("platforms");
    assert!(
        platforms.len() >= 8,
        "the compared document carries {} platforms, not the whole catalog",
        platforms.len()
    );
    assert!(
        parsed["credential_health"]["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty()),
        "the compared document carries no credential watchdog entries"
    );
    assert!(
        parsed["credential_health"]["summary_line"]
            .as_str()
            .is_some_and(|line| !line.is_empty()),
        "the compared document carries no watchdog summary line"
    );
}

/// The tool converges the quota ledger, and the CLI reads it — the mechanism the
/// byte comparison above depends on.
///
/// `xpst_auth_status` builds `QuotaManager(config.config_dir)` WITH the config,
/// so it applies `config.rate_limits` to `quotas.json` and persists the result;
/// `xpst auth status` builds the same manager WITHOUT the config and reads the
/// ledger as it stands. On a fresh profile that difference is visible: the CLI
/// answers `null` for threads and facebook (the four default rows), the tool
/// answers a number (six rows), and the ledger on disk afterwards carries six.
///
/// Without this test the byte comparison could pass on a profile where nothing
/// was converged and the two surfaces agreed for the wrong reason. It also pins
/// the direction: the tool is the writer, the CLI is the reader.
#[test]
fn the_tool_converges_the_quota_ledger_the_cli_reads() {
    let dir = profile("quota-converge", &json!({}));
    let root = dir.display().to_string();
    let env = json!({
        "XPST_FFMPEG_PATH": format!("{root}/bin/ffmpeg"),
        "XPST_FFPROBE_PATH": format!("{root}/bin/ffprobe"),
        "XPST_YTDLP_PATH": format!("{root}/bin/yt-dlp"),
    });

    let cli_document = |dir: &Path, env: &Value| -> Value {
        let mut command = Command::new(binary());
        command
            .args(["auth", "status", "--json"])
            .env("XPST_CONFIG_DIR", dir)
            .env("HOME", dir)
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .env("PYTHONHASHSEED", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        for (name, _) in std::env::vars() {
            if name.starts_with("XPST_") {
                command.env_remove(&name);
            }
        }
        command.env("XPST_CONFIG_DIR", dir).env("HOME", dir);
        for (name, value) in env.as_object().expect("env object") {
            command.env(name, value.as_str().unwrap_or_default());
        }
        let output = command.output().expect("the CLI runs");
        assert_eq!(
            output.status.code(),
            Some(0),
            "`auth status --json` exits 0"
        );
        serde_json::from_slice(&output.stdout).expect("the CLI serves JSON")
    };

    // Run #1 materializes the first-run config; nothing has converged the ledger.
    let first = cli_document(&dir, &env);
    assert!(
        !dir.join("quotas.json").exists(),
        "`auth status` must not write the quota ledger (it reads it without the config)"
    );
    for platform in ["threads", "facebook"] {
        assert_eq!(
            first["platforms"][platform]["quota_remaining"],
            Value::Null,
            "the CLI's `{platform}` row should read the four-row default ledger"
        );
    }

    // The tool, over real stdio framing.
    let mut server = Server::start(binary(), &["mcp", "start"], &dir, &env);
    server.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "quota-converge", "version": "0"},
        }),
    );
    let response = server.request(
        2,
        "tools/call",
        json!({"name": "xpst_auth_status", "arguments": {}}),
    );
    let result = &response["result"];
    assert!(
        !result["isError"].as_bool().unwrap_or(false),
        "xpst_auth_status answered an error: {}",
        result["content"][0]["text"].as_str().unwrap_or_default()
    );
    let body = result["content"][0]["text"].as_str().expect("a text body");
    let mcp: Value = serde_json::from_str(body).expect("the tool serves JSON");
    for platform in ["threads", "facebook"] {
        assert!(
            mcp["platforms"][platform]["quota_remaining"].is_number(),
            "the tool's `{platform}` row should read the converged ledger, got {}",
            mcp["platforms"][platform]["quota_remaining"]
        );
    }

    // The tool persisted the convergence, so the CLI's next read agrees.
    let ledger: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("quotas.json")).expect("the tool wrote the ledger"),
    )
    .expect("the ledger is JSON");
    let rows = ledger.as_object().expect("the ledger is an object");
    assert_eq!(
        rows.len(),
        6,
        "the converged ledger should carry the six `config.rate_limits` rows, got {:?}",
        rows.keys().collect::<Vec<_>>()
    );
    let second = cli_document(&dir, &env);
    for platform in ["threads", "facebook"] {
        assert!(
            second["platforms"][platform]["quota_remaining"].is_number(),
            "the CLI's second read should see the converged `{platform}` row"
        );
    }
}

/// A bare `xpst mcp` starts the server, because the shipped Click group is
/// `invoke_without_command=True` and `python -m xpst mcp` is the documented
/// stdio entry point. The Rust group used to print usage instead.
#[test]
fn a_bare_mcp_group_starts_the_server() {
    let dir = profile("bare", &json!({}));
    let mut server = Server::start(binary(), &["mcp"], &dir, &json!({}));
    let response = server.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "bare-group", "version": "0"},
        }),
    );
    assert_eq!(response["result"]["serverInfo"]["name"], "xpst-mcp");
    assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
}

/// The server exits cleanly when the client closes the pipe, so a supervisor
/// (the desktop shell, an agent host) can stop it without a signal.
#[test]
fn the_server_exits_zero_when_stdin_closes() {
    let dir = profile("exit", &json!({}));
    let mut child = Command::new(binary())
        .args(["mcp", "start"])
        .env("XPST_CONFIG_DIR", &dir)
        .env("HOME", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the MCP server");
    drop(child.stdin.take());
    let status = child.wait().expect("the server exits");
    assert_eq!(status.code(), Some(0), "a closed stdin is a clean shutdown");
}
