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
    /// The content hash the run's identity was derived from — recorded on the
    /// record the publish creates, as the shipped `mark_video_posted` does.
    content_hash: String,
    /// Whether this run is a TEXT post.
    ///
    /// The shipped `upload_text_to_platform` records a SUCCESS
    /// (`mark_video_posted`) but records **nothing** on failure: no
    /// `mark_video_failed`, no `update_platform_health`, only the circuit
    /// breaker and a notification. The media path (`upload_to_platform`) does
    /// record the failure. So a text post that fails leaves `state.json`
    /// untouched, and writing a dead-letter record for it was a document the
    /// shipped engine never produces — one nothing could ever clear, because
    /// `failures retry` resolves a target from a local media file and a text
    /// post has none.
    text_route: bool,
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
            text_route: false,
        })
    }

    /// Mark this run as a TEXT post, whose failures the shipped engine does not
    /// record (see [`Self::text_route`]).
    pub fn with_text_route(mut self, text_route: bool) -> Self {
        self.text_route = text_route;
        self
    }

    /// The `video_id` this sink records under.
    #[must_use]
    pub fn video_id(&self) -> &str {
        &self.video_id
    }

    /// The `source_platform` a NEW record carries.
    ///
    /// The shipped engine passes the source it fetched from
    /// (`_process_video(video, source)` → `upload_to_platform(source_platform=
    /// source)`), so a `run` record says `tiktok` and a manual post says
    /// `local`. `backfill`'s source filter reads this field, so a record that
    /// always said `local` was invisible to `xpst_backfill {"source": ...}`.
    pub fn with_source_platform(mut self, source_platform: impl Into<String>) -> Self {
        self.source_platform = source_platform.into();
        self
    }

    /// The document underneath, for a caller that wants to read it back.
    #[must_use]
    pub fn manager(&self) -> &StateManager {
        &self.manager
    }

    /// The document underneath, mutably — for the platform-health bumps the
    /// shipped `mark_video_failed` makes alongside `record_failure`.
    #[allow(dead_code)]
    pub fn manager_mut(&mut self) -> &mut StateManager {
        &mut self.manager
    }

    /// Write the document out unchanged.
    ///
    /// The shipped `CrossPostEngine.post_text` ends with `self.state.save()`
    /// whether or not anything published, so a text post that failed still
    /// MATERIALISES `state.json` — with the same facts it already had. A run
    /// that wrote nothing left the file absent where the shipped engine left a
    /// document, which is a different `state.json` for the same act.
    pub fn save(&mut self) -> Result<(), StateWriteError> {
        self.manager
            .save()
            .map_err(|error| StateWriteError::new(format!("state.json: {error}")))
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
        // The shipped `upload_text_to_platform` records NOTHING on failure — no
        // `mark_video_failed`, no `update_platform_health` — so a text post that
        // failed leaves `state.json` exactly as it was. Writing a dead-letter
        // record here made the Rust engine's document a different one for the
        // same act, and the record could never be cleared (`failures retry`
        // resolves a target from a local media file, which a text post has none
        // of).
        if self.text_route {
            return Ok(());
        }
        // The shipped `_record_failure_inner` creates a missing record with
        // `source_url: ""`, `source_platform: ""`, `caption: ""` — it does not
        // know the source or the caption. Writing them here made a failed
        // attempt's record a different document from the shipped one.
        self.manager
            .record_failure_from(&self.video_id, platform, detail, "", "")
            .map_err(|error| StateWriteError::new(format!("state.json: {error}")))?;
        // The shipped `mark_video_failed` is `record_failure` +
        // `update_platform_health(platform, "error")`, and the upload service
        // bumps it once more — so ONE failed attempt counts 3 in
        // `health.platforms.<p>.failures`. Counting 1 was a different document
        // for the same fact.
        self.manager
            .update_platform_health(platform, "error")
            .and_then(|()| self.manager.update_platform_health(platform, "error"))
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
                // `add_posted_video` creates a missing record with
                // `source_url: ""`, `source_platform: ""`, `caption: ""` — the
                // engine fills them in only where it knows the value. Writing
                // the sink's own caption/source here made a `run` record a
                // different document from the shipped one.
                //
                // The shipped `upload_service` calls `mark_video_posted` with
                // the caption it sent, the source it fetched from and the
                // content hash it computed — so a SUCCESSFUL publish's record
                // carries all three. (A FAILED attempt's record is
                // `_record_failure_inner`'s, which writes `""` for the first
                // two and `None` for the hash; see `record_failure`.)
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
            Some(DestinationOutcome::Failed(failed)) => {
                self.record_failure(&platform, &failed.detail)
            }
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
        assert!(text.contains("\"id\": \"bluesky-post-1\""), "{text}");
        assert!(text.contains("\"text-abc\""), "{text}");
        assert!(
            text.contains("\"content_hashes\": {\"hash\": \"text-abc\"}"),
            "{text}"
        );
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
        assert!(!text.contains("\"posted_to\": {\"bluesky\""), "{text}");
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
