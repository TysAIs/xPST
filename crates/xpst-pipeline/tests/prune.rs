//! The plan journal's collector: a `watch` loop must not grow `plans/` forever.
//!
//! `PlanJournal::prune` deletes the records of plans that are finished and old
//! enough to forget. The three properties that make it safe are what these tests
//! pin, because each one is a way to lose a resumable plan:
//!
//! * a plan with an **actionable** destination (no outcome yet, or a lease in
//!   flight) is never removed — that is a plan a later run would resume;
//! * a plan that settled **recently** is never removed — a retry inside the
//!   window must still find its record;
//! * a record that cannot be parsed is left alone — a damaged record is not
//!   evidence that the plan is finished.
//!
//! Everything runs against the in-crate fakes: no socket, no clock, no
//! credentials.

use std::path::{Path, PathBuf};

use xpst_core::content::ContentType;
use xpst_core::plan::{DestinationState, DestinationVerdict, RoutePlan};

use xpst_pipeline::fake::{FakeGate, FakePublisher};
use xpst_pipeline::{
    confirm, JournalSink, Pipeline, PlanJournal, PublicationContent, PublishContext, PublisherSet,
};

/// No destination in these tests has a missing credential.
static NO_BUILD_FAILURES: std::sync::LazyLock<std::collections::BTreeMap<String, String>> =
    std::sync::LazyLock::new(std::collections::BTreeMap::new);

const NOW: i64 = 1_700_000_000_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn temp_dir(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "xpst-prune-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&path).expect("create temp dir");
    path
}

fn text_verdict(platform: &str) -> DestinationVerdict {
    DestinationVerdict {
        platform: platform.to_owned(),
        accepted: true,
        state: DestinationState::Posted,
        content_type: Some("text".to_owned()),
        mode: None,
        refusals: Vec::new(),
        advisories: Vec::new(),
        transforms: Vec::new(),
    }
}

fn route(platforms: &[&str]) -> RoutePlan {
    RoutePlan {
        content_type: Some(ContentType::Text),
        accepted: platforms.iter().map(|item| (*item).to_owned()).collect(),
        destinations: platforms.iter().map(|item| text_verdict(item)).collect(),
        request_blockers: Vec::new(),
    }
}

fn content(caption: &str) -> PublicationContent {
    PublicationContent::new(format!("hash-{caption}"), caption.to_owned())
}

/// Confirm one plan for `caption` and publish it, so every destination settles.
fn settled_plan(dir: &Path, caption: &str) -> String {
    let mut gate = FakeGate::new(xpst_pipeline::fake::CallLog::new());
    let publisher = FakePublisher::publishing("x");
    let publishers = PublisherSet::new().with(&publisher);
    let mut pipeline = Pipeline::new(&mut gate, publishers);
    let mut confirmed = confirm(&route(&["x"]), &content(caption)).expect("confirm");
    let mut sink = JournalSink::new(PlanJournal::open(dir.to_path_buf()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let report = runtime
        .block_on(pipeline.publish(
            &mut confirmed,
            PublishContext {
                now_ms: NOW,
                account: "acct-1",
                owner: "prune-test",
                state: Some(&mut sink),
                account_for: None,
                build_failures: &NO_BUILD_FAILURES,
            },
        ))
        .expect("publish");
    assert!(report.entries().iter().all(|entry| entry.outcome.is_some()));
    // The record is written by `confirm`; the sink only updates it.
    let journal = PlanJournal::open(dir.to_path_buf());
    journal.confirm(&confirmed, NOW).expect("journal the plan");
    confirmed.plan_id().to_owned()
}

#[test]
fn a_finished_old_plan_is_removed_and_a_fresh_one_is_kept() {
    let dir = temp_dir("finished");
    let old = settled_plan(&dir, "old");
    let fresh = settled_plan(&dir, "fresh");
    let journal = PlanJournal::open(&dir);

    // The old record's own timestamp is rewritten to two days ago: the plan is
    // finished, and it settled long enough ago to forget.
    let path = journal.path_for(&old).expect("path");
    let text = std::fs::read_to_string(&path).expect("read");
    let mut document: serde_json::Value = serde_json::from_str(&text).expect("parse");
    document["updated_at_ms"] = serde_json::json!(NOW - 2 * DAY_MS);
    std::fs::write(&path, serde_json::to_string(&document).expect("serialise")).expect("write");

    let removed = journal.prune(NOW, DAY_MS).expect("prune");
    assert_eq!(removed, vec![old.clone()], "only the finished old plan");
    assert!(!path.exists(), "the old record is gone");
    assert!(
        journal.path_for(&fresh).expect("path").exists(),
        "a plan that settled a moment ago is kept"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unfinished_plan_is_never_removed() {
    let dir = temp_dir("unfinished");
    let journal = PlanJournal::open(&dir);
    // A record with no outcome on its destination: the plan is still in flight.
    let plan_id = "plan_0000000000000001";
    let path = journal.path_for(plan_id).expect("path");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("plans dir");
    std::fs::write(
        &path,
        serde_json::json!({
            "version": 1,
            "plan_id": plan_id,
            "content_hash": "hash",
            "updated_at_ms": NOW - 30 * DAY_MS,
            "destinations": [{
                "platform": "x",
                "attempts": 0,
                "updated_at_ms": NOW - 30 * DAY_MS,
                "outcome": null,
                "lease": null,
                "intent": null,
            }],
        })
        .to_string(),
    )
    .expect("write");

    let removed = journal.prune(NOW, DAY_MS).expect("prune");
    assert!(removed.is_empty(), "an unfinished plan was removed");
    assert!(path.exists(), "an unfinished plan's record is kept");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_leased_plan_is_never_removed() {
    let dir = temp_dir("leased");
    let journal = PlanJournal::open(&dir);
    let plan_id = "plan_0000000000000002";
    let path = journal.path_for(plan_id).expect("path");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("plans dir");
    std::fs::write(
        &path,
        serde_json::json!({
            "version": 1,
            "plan_id": plan_id,
            "content_hash": "hash",
            "updated_at_ms": NOW - 30 * DAY_MS,
            "destinations": [{
                "platform": "x",
                "attempts": 1,
                "updated_at_ms": NOW - 30 * DAY_MS,
                "outcome": {"kind": "published", "post_id": "1", "url": null},
                "lease": {"owner": "someone", "attempt_no": 1, "expires_at_ms": NOW + 60_000},
                "intent": null,
            }],
        })
        .to_string(),
    )
    .expect("write");

    let removed = journal.prune(NOW, DAY_MS).expect("prune");
    assert!(removed.is_empty(), "a leased plan was removed");
    assert!(path.exists(), "a leased plan's record is kept");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_damaged_record_is_left_alone() {
    let dir = temp_dir("damaged");
    let journal = PlanJournal::open(&dir);
    let path = journal.path_for("plan_0000000000000003").expect("path");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("plans dir");
    std::fs::write(&path, "{not json").expect("write");

    let removed = journal.prune(NOW, DAY_MS).expect("prune");
    assert!(removed.is_empty(), "a damaged record was removed");
    assert!(path.exists(), "a damaged record is left for a human");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_plans_directory_is_an_empty_store() {
    let dir = temp_dir("missing");
    let journal = PlanJournal::open(&dir);
    let removed = journal.prune(NOW, DAY_MS).expect("prune");
    assert!(removed.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
