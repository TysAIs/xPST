//! The real [`StateSink`]: `state.json`, through `xpst-state`'s manager.
//!
//! The pipeline settles a destination and then hands the standing record to a
//! sink. Tranche 4 shipped the journal (`plans/<plan-id>.json`) and no state
//! sink, so a live run would have had nowhere to record what it published. This
//! module is that place, and it is deliberately thin: it translates one
//! [`DestinationRecord`] into the `state.json` mutation the shipped engine makes
//! (`StateManager.mark_video_posted` / `record_failure`), and nothing else.
//!
//! Two rules it keeps:
//!
//! * **A published destination is recorded with the platform's own id.** The id
//!   goes under `posted_to.<platform>.id` — the canonical key — so a reader that
//!   looks for `id` finds it. A record whose id landed in a legacy key reads back
//!   as "not posted" and the next run publishes it again.
//! * **A failure is recorded as a failure, never as a post.** `record_failure`
//!   writes `errors` and the legacy `failed_attempts` map and never touches
//!   `posted_to`, so a failed upload cannot be counted as a post.
//!
//! What it deliberately does *not* do: record a `Deferred` or an `Unconfirmed`
//! destination as anything. Neither is a post and neither is a failure — the
//! journal already carries the standing outcome, and writing a failure row for a
//! post that may be live is the fabricated fact design risk #6 names.

use std::collections::BTreeMap;
use std::path::Path;

use xpst_pipeline::intent::DestinationRecord;
use xpst_pipeline::outcome::DestinationOutcome;
use xpst_pipeline::pipeline::{StateSink, StateWriteError};
use xpst_state::{PostedPost, StateManager};

/// `state.json` as the pipeline's sink.
pub struct StateDocumentSink {
    manager: StateManager,
    /// The `video_id` every destination of this run is recorded under.
    video_id: String,
    /// `source_url` for a new record (empty for a manual post, as the shipped
    /// engine passes).
    source_url: String,
    /// `source_platform` for a new record (`"local"` for a manual post).
    source_platform: String,
    /// The caption the run carried.
    caption: String,
    /// The content hash the run's identity was derived from.
    content_hash: String,
}

impl StateDocumentSink {
    /// Open `state.json` in `dir` for one run.
    pub fn open(
        dir: impl AsRef<Path>,
        video_id: impl Into<String>,
        caption: impl Into<String>,
        content_hash: impl Into<String>,
    ) -> Result<Self, StateWriteError> {
        let manager = StateManager::open(dir)
            .map_err(|error| StateWriteError::new(format!("state.json: {error}")))?;
        Ok(Self {
            manager,
            video_id: video_id.into(),
            source_url: String::new(),
            source_platform: "local".to_owned(),
            caption: caption.into(),
            content_hash: content_hash.into(),
        })
    }

    /// The `video_id` this sink records under.
    #[must_use]
    pub fn video_id(&self) -> &str {
        &self.video_id
    }

    /// The document underneath, for a caller that wants to read it back.
    #[must_use]
    pub fn manager(&self) -> &StateManager {
        &self.manager
    }

    /// Record one destination's failure directly.
    ///
    /// The pipeline's sink path settles a destination and then records it; the
    /// credential-failure branch never reaches the pipeline (there is no
    /// adapter to run), so it records the same fact here. The shipped engine
    /// does exactly this: its uploader raises, `upload_to_platform` catches it
    /// and calls `mark_video_failed`, so the record exists for a failed attempt
    /// and `failures retry` can find it. Without this write a run that failed
    /// every destination left no `state.json` at all.
    pub fn record_failure(&mut self, platform: &str, detail: &str) -> Result<(), StateWriteError> {
        self.manager
            .record_failure(&self.video_id, platform, detail)
            .map_err(|error| StateWriteError::new(format!("state.json: {error}")))
    }

    /// Write one destination's standing outcome into `state.json`.
    fn apply(&mut self, record: &DestinationRecord) -> Result<(), StateWriteError> {
        let platform = record.platform().to_owned();
        match record.outcome() {
            Some(DestinationOutcome::Published(published)) => {
                let mut posted = BTreeMap::new();
                posted.insert(
                    platform,
                    PostedPost::new(
                        published.post_id.clone(),
                        published.url.clone().unwrap_or_default(),
                    ),
                );
                self.manager
                    .record_published_post(
                        &self.video_id,
                        &self.source_url,
                        &self.source_platform,
                        &posted,
                        &self.caption,
                        Some(&self.content_hash),
                    )
                    .map_err(|error| StateWriteError::new(format!("state.json: {error}")))
            }
            Some(DestinationOutcome::Failed(failed)) => self
                .manager
                .record_failure(&self.video_id, &platform, &failed.detail)
                .map_err(|error| StateWriteError::new(format!("state.json: {error}"))),
            // A dedupe no-op is not a post this run made, a deferral is not a
            // failure, a refusal is not a failure, and an unconfirmed attempt may
            // be live — none of them is a `state.json` fact.
            Some(
                DestinationOutcome::SkippedDuplicate(_)
                | DestinationOutcome::Deferred(_)
                | DestinationOutcome::Refused(_)
                | DestinationOutcome::Unconfirmed(_),
            )
            | None => Ok(()),
        }
    }
}

impl StateSink for StateDocumentSink {
    fn record(
        &mut self,
        _plan_id: &str,
        _now_ms: i64,
        record: &DestinationRecord,
    ) -> Result<(), StateWriteError> {
        self.apply(record)
    }

    /// The claim half is the journal's job, not `state.json`'s.
    ///
    /// `state.json` has no attempt-lease concept and inventing one would be a
    /// second source of truth for "who is publishing what". The journal
    /// (`JournalSink`) is the durable lease record; this sink only writes facts
    /// the platform confirmed.
    fn claim(
        &mut self,
        _plan_id: &str,
        _now_ms: i64,
        _record: &DestinationRecord,
    ) -> Result<(), StateWriteError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xpst_core::ingest::DestinationCapability;
    use xpst_core::plan::RouteRequest;
    use xpst_pipeline::fake::{FakeGate, FakePublisher};
    use xpst_pipeline::intent::PublicationContent;
    use xpst_pipeline::pipeline::PublishContext;
    use xpst_pipeline::provider::PublisherSet;
    use xpst_pipeline::Pipeline;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("xpst-sink-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    /// Drive one destination through the real pipeline into `state.json`.
    async fn run(dir: &std::path::Path, publisher: &FakePublisher) {
        let mut gate = FakeGate::new(xpst_pipeline::fake::CallLog::new());
        let publishers = PublisherSet::new().with(publisher);
        let mut pipeline = Pipeline::new(&mut gate, publishers);
        let request = RouteRequest::new(Vec::new(), "hello");
        let capabilities = vec![DestinationCapability::built_in("bluesky", true, true)
            .expect("bluesky is a built-in destination")];
        let plan = pipeline.plan(&request, &capabilities);
        let mut confirmed = pipeline
            .confirm(&plan, &PublicationContent::new("hash", "hello"))
            .expect("confirm");
        let mut sink = StateDocumentSink::open(dir, "text-abc", "hello", "hash").expect("open");
        pipeline
            .publish(
                &mut confirmed,
                PublishContext {
                    now_ms: 1_000,
                    account: "default",
                    owner: "test",
                    state: Some(&mut sink),
                    account_for: None,
                    build_failures: &std::collections::BTreeMap::new(),
                },
            )
            .await
            .expect("publish");
    }

    #[tokio::test]
    async fn a_published_destination_lands_under_the_canonical_id_key() {
        let dir = scratch("published");
        let publisher = FakePublisher::publishing("bluesky");
        run(&dir, &publisher).await;
        let text = std::fs::read_to_string(dir.join("state.json")).expect("state");
        assert!(text.contains("\"id\":\"bluesky-post-1\""), "{text}");
        assert!(text.contains("\"text-abc\""), "{text}");
        assert!(text.contains("\"hash\""), "{text}");
    }

    #[tokio::test]
    async fn a_failure_is_recorded_as_an_error_and_never_as_a_post() {
        let dir = scratch("failed");
        let publisher = FakePublisher::scripted("bluesky").then(
            xpst_pipeline::provider::ProviderOutcome::permanent(
                "BLUESKY_REJECTED",
                "InvalidRequest",
            ),
        );
        run(&dir, &publisher).await;
        let text = std::fs::read_to_string(dir.join("state.json")).expect("state");
        assert!(text.contains("InvalidRequest"), "{text}");
        assert!(
            !text.contains("\"posted_to\": {\n    \"bluesky\""),
            "{text}"
        );
    }

    #[tokio::test]
    async fn an_unconfirmed_attempt_writes_no_post_and_no_error() {
        let dir = scratch("unconfirmed");
        let publisher = FakePublisher::scripted("bluesky").then(
            xpst_pipeline::provider::ProviderOutcome::unknown("answer lost".to_owned()),
        );
        run(&dir, &publisher).await;
        let text = std::fs::read_to_string(dir.join("state.json")).unwrap_or_default();
        assert!(!text.contains("answer lost"), "{text}");
        assert!(!text.contains("bluesky-post"), "{text}");
    }
}
