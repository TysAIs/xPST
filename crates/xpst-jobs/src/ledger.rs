//! The durable job ledger: one JSON document, written atomically under an
//! exclusive lock, that survives a crash and a second process.
//!
//! The ledger is the job model's memory. It answers three questions the
//! scheduler asks before every publish — which jobs are due, how many publishes
//! this destination has spent in the trailing 24 hours, and what happened to a
//! job by id — so a mistake here does not produce a wrong number in a report; it
//! publishes the same content twice, or hands an account a fresh daily budget
//! after a restart.
//!
//! It is built on [`xpst_state::JsonDocument`], which already provides the three
//! properties that matter:
//!
//! * **Atomicity** — temp file, `fsync`, `rename`. A crash leaves the whole old
//!   document or the whole new one.
//! * **Cross-process exclusion** — every read-modify-write runs under an
//!   exclusive advisory lock on `<file>.lock`, and the read happens *inside* the
//!   critical section, so a second process cannot apply a decision to a stale
//!   snapshot.
//! * **Corruption fails closed** — an unparseable document is an error, never a
//!   reset. An empty ledger means "nothing has ever been published", which is an
//!   instruction to publish everything again.
//!
//! The document shape is this crate's own (it is not `state.json`, which Python
//! also reads and writes), so it carries a schema version and refuses a version
//! it does not know rather than guessing.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use xpst_state::{JsonDocument, StateError};

use crate::state::{Job, JobState};

/// The ledger file name, beside `state.json` and `schedule.json`.
pub const LEDGER_FILE_NAME: &str = "publish_jobs.json";

/// The document schema this build writes and reads.
pub const LEDGER_VERSION: u64 = 1;

/// A ledger past this size is corruption or an attack on memory, not a record of
/// a few thousand posts.
///
/// The ledger holds one row per job and grows with the account's history, so it
/// raises the shared document primitive's 4 MiB default rather than inheriting a
/// ceiling sized for a plan journal.
pub const MAX_LEDGER_BYTES: u64 = 64 * 1024 * 1024;

/// Errors from the ledger.
#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("publish job ledger {path} is unreadable: {message}")]
    Corrupt { path: String, message: String },

    #[error(
        "publish job ledger {path} has schema version {version}; this engine reads v{supported}"
    )]
    UnsupportedVersion {
        path: String,
        version: u64,
        supported: u64,
    },

    #[error("publish job {id} does not exist")]
    NotFound { id: String },

    #[error("publish job {id} is in state `{state}` and cannot be {action}")]
    IllegalState {
        id: String,
        state: String,
        action: String,
    },

    #[error(transparent)]
    State(#[from] StateError),
}

/// The on-disk document.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LedgerDocument {
    version: u64,
    /// Jobs in creation order. A caller that wants a queue sorts by
    /// `scheduled_for_ms`; the file keeps creation order so a diff is readable.
    jobs: Vec<Job>,
}

impl Default for LedgerDocument {
    fn default() -> Self {
        Self {
            version: LEDGER_VERSION,
            jobs: Vec::new(),
        }
    }
}

/// The job ledger for one config directory.
#[derive(Debug, Clone)]
pub struct JobLedger {
    document: JsonDocument,
}

impl JobLedger {
    /// The ledger under `config_dir`.
    #[must_use]
    pub fn at(config_dir: &Path) -> Self {
        Self {
            document: JsonDocument::at(config_dir.join(LEDGER_FILE_NAME))
                .with_max_bytes(MAX_LEDGER_BYTES),
        }
    }

    /// The ledger file path.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.document.path().to_path_buf()
    }

    /// Every job, in creation order. An absent ledger is an empty ledger; a
    /// corrupt one is an error.
    pub fn jobs(&self) -> Result<Vec<Job>, LedgerError> {
        Ok(self.read_document()?.jobs)
    }

    /// One job by id.
    pub fn get(&self, id: &str) -> Result<Job, LedgerError> {
        self.read_document()?
            .jobs
            .into_iter()
            .find(|job| job.id == id)
            .ok_or_else(|| LedgerError::NotFound { id: id.to_string() })
    }

    /// Insert a new job. A duplicate id is a caller error, not an overwrite.
    pub fn insert(&self, job: Job) -> Result<Job, LedgerError> {
        let id = job.id.clone();
        self.update(|document| {
            if document.jobs.iter().any(|existing| existing.id == id) {
                return Err(LedgerError::IllegalState {
                    id: id.clone(),
                    state: "present".to_string(),
                    action: "created twice".to_string(),
                });
            }
            document.jobs.push(job.clone());
            Ok(job)
        })
    }

    /// Apply `mutate` to one job and persist the result.
    ///
    /// The mutation runs inside the lock against the freshest document, so two
    /// processes settling two different destinations of the same job cannot lose
    /// each other's write.
    pub fn update_job<F>(&self, id: &str, mutate: F) -> Result<Job, LedgerError>
    where
        F: FnOnce(&mut Job) -> Result<(), LedgerError>,
    {
        let id = id.to_string();
        self.update(|document| {
            let job = document
                .jobs
                .iter_mut()
                .find(|job| job.id == id)
                .ok_or_else(|| LedgerError::NotFound { id: id.clone() })?;
            mutate(job)?;
            Ok(job.clone())
        })
    }

    /// The settled publish instants for one destination, from every job.
    ///
    /// This is the daily-cap ledger's input. Only outcomes that spent a slot
    /// count ([`crate::state::TargetOutcome::counts_against_cap`]), so a failed
    /// attempt does not consume the account's budget.
    pub fn publishes_for(&self, destination: &str) -> Result<Vec<i64>, LedgerError> {
        let mut instants: Vec<i64> = self
            .read_document()?
            .jobs
            .iter()
            .flat_map(|job| job.outcomes.iter())
            .filter(|outcome| outcome.destination == destination && outcome.counts_against_cap())
            .map(|outcome| outcome.settled_ms)
            .collect();
        instants.sort_unstable();
        Ok(instants)
    }

    /// Jobs that are waiting and due at or before `now_ms`, oldest first.
    ///
    /// A `queued` job is due immediately; a `scheduled` job is due once its
    /// instant has passed. Terminal jobs are never due.
    pub fn due(&self, now_ms: i64) -> Result<Vec<Job>, LedgerError> {
        let mut due: Vec<Job> = self
            .read_document()?
            .jobs
            .into_iter()
            .filter(|job| match job.state {
                JobState::Queued => true,
                JobState::Scheduled => job.scheduled_for_ms.is_some_and(|at| at <= now_ms),
                _ => false,
            })
            .collect();
        due.sort_by_key(|job| (job.scheduled_for_ms.unwrap_or(i64::MIN), job.created_ms));
        Ok(due)
    }

    fn read_document(&self) -> Result<LedgerDocument, LedgerError> {
        let path = self.path().display().to_string();
        let Some(text) = self.document.read()? else {
            return Ok(LedgerDocument::default());
        };
        if text.len() as u64 > MAX_LEDGER_BYTES {
            return Err(LedgerError::Corrupt {
                path,
                message: format!(
                    "{} bytes exceeds the {MAX_LEDGER_BYTES}-byte limit",
                    text.len()
                ),
            });
        }
        let document: LedgerDocument =
            serde_json::from_str(&text).map_err(|error| LedgerError::Corrupt {
                path: path.clone(),
                message: error.to_string(),
            })?;
        if document.version != LEDGER_VERSION {
            return Err(LedgerError::UnsupportedVersion {
                path,
                version: document.version,
                supported: LEDGER_VERSION,
            });
        }
        Ok(document)
    }

    fn update<T, F>(&self, op: F) -> Result<T, LedgerError>
    where
        F: FnOnce(&mut LedgerDocument) -> Result<T, LedgerError>,
    {
        self.document.update(|current| {
            let mut document = match current {
                None => LedgerDocument::default(),
                Some(text) => {
                    let path = self.path().display().to_string();
                    let parsed: LedgerDocument =
                        serde_json::from_str(text).map_err(|error| LedgerError::Corrupt {
                            path: path.clone(),
                            message: error.to_string(),
                        })?;
                    if parsed.version != LEDGER_VERSION {
                        return Err(LedgerError::UnsupportedVersion {
                            path,
                            version: parsed.version,
                            supported: LEDGER_VERSION,
                        });
                    }
                    parsed
                }
            };
            let out = op(&mut document)?;
            let text =
                serde_json::to_string_pretty(&document).map_err(|error| LedgerError::Corrupt {
                    path: self.path().display().to_string(),
                    message: error.to_string(),
                })?;
            Ok((text, out))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::AcceptedTarget;
    use crate::request::{Content, PublishRequest, PublishTarget};
    use crate::state::{Job, JobState, PlatformError, PublishEvidence, TargetOutcome};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xpst-jobs-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn job(id: &str, destinations: &[&str], now_ms: i64) -> Job {
        let request = PublishRequest::new(
            Content::text("hello"),
            destinations
                .iter()
                .map(|name| PublishTarget::new(*name))
                .collect(),
        );
        let accepted = destinations
            .iter()
            .map(|name| AcceptedTarget {
                destination: (*name).to_string(),
                caption: "hello".to_string(),
                visibility: None,
                route: "api".to_string(),
                advisories: Vec::new(),
            })
            .collect();
        Job::new(id, request, accepted, now_ms)
    }

    #[test]
    fn an_absent_ledger_is_empty_not_an_error() {
        let dir = scratch("absent");
        let ledger = JobLedger::at(&dir);
        assert!(ledger.jobs().unwrap().is_empty());
        assert!(!ledger.path().exists(), "a read must not create the file");
    }

    #[test]
    fn a_job_round_trips_through_the_document() {
        let dir = scratch("roundtrip");
        let ledger = JobLedger::at(&dir);
        ledger.insert(job("job-1", &["x"], 1_000)).unwrap();
        let read = ledger.get("job-1").unwrap();
        assert_eq!(read.state, JobState::Queued);
        assert_eq!(read.accepted.len(), 1);
        assert_eq!(read.accepted[0].destination, "x");
    }

    #[test]
    fn a_duplicate_id_is_refused_not_overwritten() {
        let dir = scratch("duplicate");
        let ledger = JobLedger::at(&dir);
        ledger.insert(job("job-1", &["x"], 1_000)).unwrap();
        let err = ledger
            .insert(job("job-1", &["bluesky"], 2_000))
            .unwrap_err();
        assert!(matches!(err, LedgerError::IllegalState { .. }));
        assert_eq!(ledger.get("job-1").unwrap().accepted[0].destination, "x");
    }

    #[test]
    fn settling_one_destination_keeps_the_other_pending() {
        let dir = scratch("settle");
        let ledger = JobLedger::at(&dir);
        ledger
            .insert(job("job-1", &["x", "bluesky"], 1_000))
            .unwrap();
        ledger
            .update_job("job-1", |job| {
                job.transition(JobState::Publishing, 2_000).unwrap();
                job.settle(
                    TargetOutcome::published(
                        PublishEvidence::Published {
                            destination: "x".into(),
                            post_id: "1".into(),
                            url: None,
                        },
                        3_000,
                    ),
                    3_000,
                )
                .unwrap();
                Ok(())
            })
            .unwrap();
        let read = ledger.get("job-1").unwrap();
        assert_eq!(read.state, JobState::Publishing);
        assert_eq!(read.pending_destinations(), vec!["bluesky"]);
    }

    #[test]
    fn the_cap_ledger_counts_publishes_and_not_failures() {
        let dir = scratch("caps");
        let ledger = JobLedger::at(&dir);
        ledger
            .insert(job("job-1", &["x", "bluesky"], 1_000))
            .unwrap();
        ledger
            .update_job("job-1", |job| {
                job.transition(JobState::Publishing, 2_000).unwrap();
                job.settle(
                    TargetOutcome::published(
                        PublishEvidence::Published {
                            destination: "x".into(),
                            post_id: "1".into(),
                            url: None,
                        },
                        5_000,
                    ),
                    5_000,
                )
                .unwrap();
                job.settle(
                    TargetOutcome::failed(PlatformError::new("bluesky", "boom", true), 6_000),
                    6_000,
                )
                .unwrap();
                Ok(())
            })
            .unwrap();
        // The confirmed publish spent a slot; the failure spent none.
        assert_eq!(ledger.publishes_for("x").unwrap(), vec![5_000]);
        assert!(ledger.publishes_for("bluesky").unwrap().is_empty());
    }

    #[test]
    fn a_confirmed_publish_is_never_overwritten_by_a_later_failure() {
        let dir = scratch("no-overwrite");
        let ledger = JobLedger::at(&dir);
        ledger.insert(job("job-1", &["x"], 1_000)).unwrap();
        ledger
            .update_job("job-1", |job| {
                job.transition(JobState::Publishing, 2_000).unwrap();
                job.settle(
                    TargetOutcome::published(
                        PublishEvidence::Published {
                            destination: "x".into(),
                            post_id: "1".into(),
                            url: None,
                        },
                        5_000,
                    ),
                    5_000,
                )
                .unwrap();
                // A retry that fails must not erase the fact that it published.
                // The job is already `published`, so a stray settle is a no-op.
                job.settle(
                    TargetOutcome::failed(PlatformError::new("x", "boom", true), 7_000),
                    7_000,
                )
                .unwrap();
                Ok(())
            })
            .unwrap();
        let read = ledger.get("job-1").unwrap();
        assert_eq!(read.state, JobState::Published);
        assert_eq!(read.outcomes.len(), 1);
        assert!(read.outcomes[0].evidence.is_some());
        assert_eq!(ledger.publishes_for("x").unwrap(), vec![5_000]);
    }

    #[test]
    fn the_ledger_raises_the_document_ceiling_it_inherits() {
        // The shared primitive defaults to 4 MiB (a plan journal's size); the
        // ledger holds one row per job and must not inherit that ceiling. Prove
        // the raised ceiling is live by writing a document past the default and
        // reading it back.
        let dir = scratch("ceiling");
        let ledger = JobLedger::at(&dir);
        ledger.insert(job("job-1", &["x"], 1_000)).unwrap();
        let text = std::fs::read_to_string(ledger.path()).unwrap();
        let padding = "x".repeat(5 * 1024 * 1024);
        let padded = text.replacen(
            "\"jobs\": [",
            &format!("\"padding\": \"{padding}\",\n  \"jobs\": ["),
            1,
        );
        std::fs::write(ledger.path(), padded).unwrap();
        // Past the 4 MiB default, inside the ledger's own 64 MiB ceiling.
        assert!(
            ledger.jobs().is_ok(),
            "the ledger must read past the default ceiling"
        );
    }

    #[test]
    fn a_corrupt_ledger_fails_closed() {
        let dir = scratch("corrupt");
        let ledger = JobLedger::at(&dir);
        std::fs::write(ledger.path(), "{not json").unwrap();
        let err = ledger.jobs().unwrap_err();
        assert!(matches!(err, LedgerError::Corrupt { .. }));
        // The file is left alone, not reset.
        assert_eq!(std::fs::read_to_string(ledger.path()).unwrap(), "{not json");
    }

    #[test]
    fn an_unknown_schema_version_is_refused() {
        let dir = scratch("version");
        let ledger = JobLedger::at(&dir);
        std::fs::write(ledger.path(), r#"{"version": 99, "jobs": []}"#).unwrap();
        let err = ledger.jobs().unwrap_err();
        assert!(matches!(
            err,
            LedgerError::UnsupportedVersion { version: 99, .. }
        ));
    }

    #[test]
    fn due_returns_queued_and_past_scheduled_jobs_only() {
        let dir = scratch("due");
        let ledger = JobLedger::at(&dir);
        ledger.insert(job("queued", &["x"], 1_000)).unwrap();
        let mut scheduled = job("scheduled", &["x"], 1_000);
        scheduled.state = JobState::Scheduled;
        scheduled.scheduled_for_ms = Some(5_000);
        ledger.insert(scheduled).unwrap();
        let mut future = job("future", &["x"], 1_000);
        future.state = JobState::Scheduled;
        future.scheduled_for_ms = Some(50_000);
        ledger.insert(future).unwrap();

        let due: Vec<String> = ledger
            .due(10_000)
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert_eq!(due, vec!["queued", "scheduled"]);
    }
}
