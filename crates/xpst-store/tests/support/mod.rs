//! Shared test scaffolding: throwaway directories and the schema helpers the
//! migration tests compare against.
//!
//! The Python parity runner and the canonical fixture that lived here were
//! removed with the parity harness (M0.2). What remains is what the behavioural
//! tests still need: a scratch directory, the historical schema used to
//! simulate an operator's older ledger, and the fingerprint/version readers
//! that prove a migration did not change the schema.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rusqlite::Connection;

/// A directory under the session scratch area, removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "xpst-store-{}-{}-{}",
            label,
            std::process::id(),
            id
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The pre-migration `metric_snapshots` schema (xPST commit 02930c0^), used to
/// simulate an operator's older ledger. Historical text: do not "modernise".
pub const LEGACY_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS metric_snapshots (
    platform    TEXT NOT NULL,
    post_id     TEXT NOT NULL,
    captured_at TEXT NOT NULL,
    views       INTEGER,
    likes       INTEGER,
    comments    INTEGER,
    shares      INTEGER,
    reposts     INTEGER,
    saves       INTEGER,
    extra       TEXT,
    PRIMARY KEY (platform, post_id, captured_at)
);
CREATE INDEX IF NOT EXISTS idx_snapshots_post
    ON metric_snapshots (platform, post_id);

CREATE TABLE IF NOT EXISTS cross_post_groups (
    content_hash  TEXT PRIMARY KEY,
    video_id      TEXT NOT NULL,
    caption       TEXT,
    source_url    TEXT,
    created_at    TEXT NOT NULL,
    platforms_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS follower_snapshots (
    platform    TEXT NOT NULL,
    count       INTEGER NOT NULL,
    captured_at TEXT NOT NULL,
    PRIMARY KEY (platform, captured_at)
);
";

/// Create a ledger with the historical schema and a couple of rows in it.
pub fn create_legacy_db(path: &Path) -> Connection {
    let conn = Connection::open(path).expect("open legacy db");
    conn.execute_batch(LEGACY_SCHEMA_SQL)
        .expect("legacy schema");
    conn.execute(
        "INSERT INTO metric_snapshots
         (platform, post_id, captured_at, views, likes, comments, shares, reposts, saves, extra)
         VALUES ('youtube', 'fic-legacy-0001', '2026-10-01T09:00:00+00:00', 500, 20, 3, 1, 0, 2, '{\"quotes\": 1}')",
        [],
    )
    .expect("legacy row 1");
    conn.execute(
        "INSERT INTO metric_snapshots
         (platform, post_id, captured_at, views, likes, comments, shares, reposts, saves, extra)
         VALUES ('x', 'fic-legacy-0002', '2026-10-02T09:00:00+00:00', 15, 1, NULL, NULL, NULL, NULL, NULL)",
        [],
    )
    .expect("legacy row 2");
    conn
}

/// `sqlite_master` text, in a stable order — any DDL difference shows up here.
pub fn schema_fingerprint(path: &Path) -> String {
    let conn = Connection::open(path).expect("open for fingerprint");
    let mut stmt = conn
        .prepare(
            "SELECT type, name, tbl_name, ifnull(sql, '') FROM sqlite_master ORDER BY type, name",
        )
        .expect("prepare fingerprint");
    let rows: Vec<String> = stmt
        .query_map([], |row| {
            Ok(format!(
                "{}|{}|{}|{}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?
            ))
        })
        .expect("query fingerprint")
        .map(Result::unwrap)
        .collect();
    rows.join("\n")
}

pub fn schema_version(path: &Path) -> i64 {
    Connection::open(path)
        .expect("open for schema_version")
        .query_row("PRAGMA schema_version", [], |row| row.get(0))
        .expect("schema_version")
}

pub fn journal_mode(path: &Path) -> String {
    Connection::open(path)
        .expect("open for journal_mode")
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal_mode")
}
