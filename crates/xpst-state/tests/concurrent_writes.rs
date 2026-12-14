//! Concurrent writers of the same target, and the temp-name contract that makes
//! them safe.
//!
//! `write_atomic_bytes` is the shared write primitive behind `state.json`,
//! `schedule.json`, the publish-job ledger, `quotas.json` and the first-run
//! `config.yaml`. Two of those paths take no lock at all (config
//! materialisation and the quota ledger), so two writers in one process can
//! reach the primitive at the same instant — and they did: the M0.2 worker
//! caught `contract.rs`'s shared scratch profile failing with "could not create
//! its config file" because the loser of a same-nanosecond temp-name collision
//! renamed the FIRST temp name over the target after the winner had already
//! moved it away, so its rename failed `ENOENT`.
//!
//! This test pins the outcome: every concurrent write succeeds, the target is
//! one writer's complete payload, and no temp file survives. The name-generator
//! half (unique per call, not per clock tick) is pinned by
//! `store::tests::temp_names_are_unique_per_call_not_per_clock_tick`, which can
//! call the private generator directly.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

use support::TempDir;
use xpst_state::store::write_atomic_bytes;

/// Writers and rounds are chosen so the pre-fix primitive fails on every run
/// rather than occasionally: measured on unmodified `origin/main` (983770a),
/// 16 writers × 400 rounds lost 171 of 6400 writes and left 171 temp files.
/// A regression test that only fails sometimes is a flake with a comment.
const WRITERS: usize = 16;
const ROUNDS: usize = 400;

/// Every writer hammers one target. No write may fail, the target must be one
/// writer's complete payload (never a mixture), and no temp file may survive.
#[test]
fn concurrent_writers_of_one_target_all_succeed() {
    let temp = TempDir::new("same-target");
    let target = temp.path().join("config.yaml");

    let barrier = Arc::new(Barrier::new(WRITERS));
    let failures = Arc::new(AtomicUsize::new(0));
    let first_error = Arc::new(Mutex::new(String::new()));

    let mut handles = Vec::new();
    for writer in 0..WRITERS {
        let barrier = Arc::clone(&barrier);
        let failures = Arc::clone(&failures);
        let first_error = Arc::clone(&first_error);
        let target = target.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            for round in 0..ROUNDS {
                // A payload long enough to be torn if the rename were not
                // atomic, and unique per writer so a mixed document is
                // detectable.
                let payload = format!("writer: {writer}\nround: {round}\n{}", "x".repeat(4096));
                if let Err(err) = write_atomic_bytes(&target, payload.as_bytes()) {
                    failures.fetch_add(1, Ordering::Relaxed);
                    let mut slot = first_error.lock().unwrap();
                    if slot.is_empty() {
                        *slot = err.to_string();
                    }
                }
            }
        }));
    }
    for handle in handles {
        handle.join().expect("writer thread panicked");
    }

    let failed = failures.load(Ordering::Relaxed);
    let message = first_error.lock().unwrap().clone();
    assert_eq!(
        failed,
        0,
        "{failed} of {} concurrent writes to one target failed; first error: {message}",
        WRITERS * ROUNDS
    );

    let document = std::fs::read_to_string(&target).expect("the target exists");
    assert!(
        document.starts_with("writer: ") && document.ends_with(&"x".repeat(4096)),
        "the target is not one writer's complete payload: {:?}",
        &document[..document.len().min(64)]
    );

    let leftovers: Vec<String> = std::fs::read_dir(temp.path())
        .expect("read the target directory")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.contains(".tmp."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temporary files were left behind: {leftovers:?}"
    );
}
