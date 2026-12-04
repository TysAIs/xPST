//! The publish job payload: the document every surface serves.
//!
//! `xpst_publish_job` (MCP), the CLI and — in the next slice — the HTTP route all
//! answer with the same document, because the builder lives here, below all of
//! them. The shape is xPST's own; it is the job record plus the two things a
//! caller needs to act on it: the validation verdict that produced it, and the
//! cap arithmetic that decides when it may run.
//!
//! Four actions, one tool, one document:
//!
//! * `create` — validate a request, and either create a job or answer the
//!   refusals. A request that validates to nothing creates nothing.
//! * `status` — one job by id.
//! * `list` — the queue, oldest first, with each job's cap verdict.
//! * `cancel` — cancel a job that has not settled.
//!
//! Two rules that are contract:
//!
//! * **A create that publishes nowhere is an error, not an empty job.** The
//!   payload carries every refusal, so an agent can fix the request instead of
//!   polling a job that will never run.
//! * **The cap verdict is computed, never assumed.** `list` and `status` ask the
//!   same [`xpst_jobs::caps`] function the scheduler asks, so a caller reading
//!   the payload sees the answer the scheduler will act on.
//!
//! Nothing here publishes, uploads or opens a socket: every action is a local
//! document read or write.

use std::path::Path;

use serde_json::{json, Map, Value};

use xpst_core::content::content_profile;
use xpst_core::ingest::DestinationCapability;
use xpst_core::visibility::TiktokRoute;
use xpst_jobs::caps::{self, CapRequest};
use xpst_jobs::request::{self, Content, MediaSource, PublishRequest, PublishTarget, Schedule};
use xpst_jobs::state::{Job, JobState, PlatformError, PublishEvidence, TargetOutcome};
use xpst_jobs::{JobLedger, LedgerError, ValidationContext};
use xpst_limits::Platform;

use crate::config_view::ConfigView;

/// The four actions the tool serves.
pub const ACTIONS: [&str; 4] = ["create", "status", "list", "cancel"];

/// `DEFAULT_CONFIG`'s `accounts.<platform>.enabled`, which is what Python's
/// `getattr(account, "enabled", False)` resolves to when the file omits the key.
///
/// Same table `xpst-surface::preflight` uses; a job and a preflight must not
/// disagree about whether a destination is on.
const DEFAULT_ENABLED: [&str; 4] = ["youtube", "x", "instagram", "tiktok"];

/// A failure the tool reports as an error document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobFailure {
    /// Stable code (`JOB_UNKNOWN`, `JOB_NOT_CANCELLABLE`, `JOB_REQUEST_INVALID`).
    pub code: String,
    pub message: String,
    /// The refusals that produced the failure, when it was a validation.
    pub refusals: Vec<request::Refusal>,
}

impl JobFailure {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            refusals: Vec::new(),
        }
    }

    /// The error document an agent reads.
    #[must_use]
    pub fn to_payload(&self) -> Value {
        let mut payload = Map::new();
        payload.insert("ok".to_string(), Value::Bool(false));
        payload.insert("error".to_string(), json!(self.code));
        payload.insert("message".to_string(), json!(self.message));
        if !self.refusals.is_empty() {
            payload.insert(
                "refusals".to_string(),
                Value::Array(self.refusals.iter().map(refusal_value).collect()),
            );
        }
        Value::Object(payload)
    }
}

impl From<LedgerError> for JobFailure {
    fn from(error: LedgerError) -> Self {
        let code = match &error {
            LedgerError::NotFound { .. } => "JOB_UNKNOWN",
            LedgerError::Corrupt { .. } | LedgerError::UnsupportedVersion { .. } => {
                "JOB_LEDGER_UNREADABLE"
            }
            LedgerError::IllegalState { .. } => "JOB_ILLEGAL_STATE",
            LedgerError::State(_) => "JOB_LEDGER_IO",
        };
        Self::new(code, error.to_string())
    }
}

/// Everything the tool needs: the profile directory, the config view, and the
/// caller's clock.
pub struct JobContext<'a> {
    pub config_dir: &'a Path,
    pub view: &'a ConfigView,
    pub now_ms: i64,
}

impl JobContext<'_> {
    fn ledger(&self) -> JobLedger {
        JobLedger::at(self.config_dir)
    }

    /// The per-destination capabilities a job validates against.
    ///
    /// `authenticated` is `false` with no detail on purpose: this surface does
    /// not probe a credential, and "we did not look" must not read as "missing".
    fn capabilities(&self) -> Vec<DestinationCapability> {
        xpst_core::content::PUBLISH_DESTINATIONS
            .iter()
            .map(|platform| {
                let enabled = self.platform_enabled(platform);
                DestinationCapability::built_in(platform, enabled, false)
                    .unwrap_or_else(|| DestinationCapability::undeclared(platform, enabled, false))
            })
            .collect()
    }

    fn platform_enabled(&self, platform: &str) -> bool {
        self.view
            .section("accounts")
            .and_then(|accounts| accounts.get(platform))
            .and_then(|section| section.get("enabled"))
            .and_then(xpst_config::Value::as_bool)
            .unwrap_or_else(|| DEFAULT_ENABLED.contains(&platform))
    }

    /// The operator's configured daily cap for a destination, when one is set.
    fn configured_cap(&self, platform: &str) -> Option<i64> {
        self.view.section_int("rate_limits", platform)
    }

    /// The TikTok route configuration the visibility registry reads.
    fn tiktok(&self) -> Option<TiktokRoute> {
        let accounts = self.view.section("accounts")?;
        let section = accounts.get("tiktok")?.as_mapping()?;
        Some(TiktokRoute {
            provider: text_field(section, "provider"),
            draft_mode: text_field(section, "draft_mode"),
            publish_mode: text_field(section, "publish_mode"),
        })
    }

    fn validation_context(&self) -> ValidationContext {
        let mut context = ValidationContext::new(self.capabilities());
        if let Some(tiktok) = self.tiktok() {
            context = context.with_tiktok(tiktok);
        }
        context
    }
}

/// `str(getattr(account, field, "") or "")` — a non-string scalar is its own
/// text, which is what the shipped engine's `str(...)` does.
fn text_field(section: &xpst_config::Mapping, field: &str) -> String {
    match section.get(field) {
        Some(xpst_config::Value::String(text)) => text.clone(),
        Some(xpst_config::Value::Number(number)) => number.to_string(),
        Some(xpst_config::Value::Bool(flag)) => {
            if *flag {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        _ => String::new(),
    }
}

/// `action: create` — validate, then create a job or answer the refusals.
pub fn create(context: &JobContext<'_>, arguments: &Value) -> Result<Value, JobFailure> {
    let request = parse_request(arguments)?;
    let validation = request::validate(&request, &context.validation_context());
    if !validation.is_publishable() {
        let mut failure = JobFailure::new(
            "JOB_REQUEST_INVALID",
            "the request would publish nowhere; nothing was created",
        );
        failure.refusals = validation.all_refusals().into_iter().cloned().collect();
        return Err(failure);
    }

    let id = uuid::Uuid::new_v4().to_string();
    let mut job = Job::new(id, request, validation.accepted.clone(), context.now_ms);

    // A scheduled request starts in `scheduled`; a `now` request is `queued`.
    if let Schedule::At { at_ms } = job.request.schedule {
        job.state = JobState::Scheduled;
        job.scheduled_for_ms = Some(at_ms);
    }

    let stored = context.ledger().insert(job)?;
    Ok(created_payload(context, &stored, &validation))
}

/// `action: status` — one job by id.
pub fn status(context: &JobContext<'_>, arguments: &Value) -> Result<Value, JobFailure> {
    let id = required_id(arguments)?;
    let job = context.ledger().get(&id)?;
    Ok(job_payload(context, &job))
}

/// `action: list` — the queue, oldest first.
pub fn list(context: &JobContext<'_>, arguments: &Value) -> Result<Value, JobFailure> {
    let ledger = context.ledger();
    let mut jobs = ledger.jobs()?;
    if let Some(state) = arguments.get("state").and_then(Value::as_str) {
        let wanted = JobState::parse(state.trim()).ok_or_else(|| {
            JobFailure::new(
                "JOB_REQUEST_INVALID",
                format!(
                    "`{state}` is not a job state; choose one of queued, scheduled, publishing, \
                     published, failed, cancelled"
                ),
            )
        })?;
        jobs.retain(|job| job.state == wanted);
    }
    jobs.sort_by_key(|job| (job.scheduled_for_ms.unwrap_or(i64::MIN), job.created_ms));

    let rows: Vec<Value> = jobs.iter().map(|job| job_payload(context, job)).collect();
    let mut payload = Map::new();
    payload.insert("ok".to_string(), Value::Bool(true));
    payload.insert("count".to_string(), json!(rows.len()));
    payload.insert("jobs".to_string(), Value::Array(rows));
    Ok(Value::Object(payload))
}

/// `action: cancel` — cancel a job that has not settled.
pub fn cancel(context: &JobContext<'_>, arguments: &Value) -> Result<Value, JobFailure> {
    let id = required_id(arguments)?;
    let ledger = context.ledger();
    let job = ledger.update_job(&id, |job| {
        if job.state.is_terminal() {
            return Err(LedgerError::IllegalState {
                id: job.id.clone(),
                state: job.state.as_str().to_string(),
                action: "cancelled".to_string(),
            });
        }
        job.transition(JobState::Cancelled, context.now_ms)
            .map_err(|error| LedgerError::IllegalState {
                id: job.id.clone(),
                state: error.from.as_str().to_string(),
                action: "cancelled".to_string(),
            })
    })?;
    Ok(job_payload(context, &job))
}

/// Parse the request arguments into a [`PublishRequest`].
///
/// The argument shape is the tool's own; a missing or mistyped field is a
/// `JOB_REQUEST_INVALID` with a sentence naming the field, never a default.
fn parse_request(arguments: &Value) -> Result<PublishRequest, JobFailure> {
    let content_value = arguments
        .get("content")
        .ok_or_else(|| JobFailure::new("JOB_REQUEST_INVALID", "`content` is required"))?;
    let content = parse_content(content_value)?;

    let targets_value = arguments
        .get("targets")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            JobFailure::new(
                "JOB_REQUEST_INVALID",
                "`targets` is required and must be an array of destination names or objects",
            )
        })?;
    let mut targets = Vec::with_capacity(targets_value.len());
    for entry in targets_value {
        targets.push(parse_target(entry)?);
    }

    let schedule = match arguments.get("schedule") {
        None | Some(Value::Null) => Schedule::Now,
        Some(Value::String(text)) if text.eq_ignore_ascii_case("now") => Schedule::Now,
        Some(Value::String(text)) if text.eq_ignore_ascii_case("next_free_slot") => {
            Schedule::NextFreeSlot
        }
        Some(Value::Object(map)) => {
            let mode = map.get("mode").and_then(Value::as_str).unwrap_or("");
            match mode {
                "now" => Schedule::Now,
                "next_free_slot" => Schedule::NextFreeSlot,
                "at" => {
                    let at_ms = map.get("at_ms").and_then(Value::as_i64).ok_or_else(|| {
                        JobFailure::new(
                            "JOB_REQUEST_INVALID",
                            "`schedule.at` needs an integer `at_ms` (milliseconds since the epoch)",
                        )
                    })?;
                    Schedule::At { at_ms }
                }
                other => {
                    return Err(JobFailure::new(
                        "JOB_REQUEST_INVALID",
                        format!(
                            "`{other}` is not a schedule mode; choose now, at or next_free_slot"
                        ),
                    ))
                }
            }
        }
        Some(other) => {
            return Err(JobFailure::new(
                "JOB_REQUEST_INVALID",
                format!("`schedule` must be a string or an object, got {other}"),
            ))
        }
    };

    Ok(PublishRequest::new(content, targets).with_schedule(schedule))
}

fn parse_content(value: &Value) -> Result<Content, JobFailure> {
    let object = value
        .as_object()
        .ok_or_else(|| JobFailure::new("JOB_REQUEST_INVALID", "`content` must be an object"))?;
    let content_type = object
        .get("content_type")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            JobFailure::new(
                "JOB_REQUEST_INVALID",
                "`content.content_type` is required (video, image, carousel, text)",
            )
        })?;
    let content_type = xpst_core::content::coerce_content_type(content_type)
        .map_err(|error| JobFailure::new("JOB_REQUEST_INVALID", error.to_string()))?;

    let mut media = Vec::new();
    if let Some(items) = object.get("media").and_then(Value::as_array) {
        for item in items {
            media.push(parse_media(item)?);
        }
    }
    let caption = object
        .get("caption")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    Ok(Content {
        content_type,
        media,
        caption,
    })
}

fn parse_media(value: &Value) -> Result<MediaSource, JobFailure> {
    match value {
        Value::String(path) => Ok(MediaSource::local(path.clone())),
        Value::Object(map) => {
            let kind = map.get("kind").and_then(Value::as_str).unwrap_or("");
            match kind {
                "local" => map
                    .get("path")
                    .and_then(Value::as_str)
                    .map(MediaSource::local)
                    .ok_or_else(|| {
                        JobFailure::new("JOB_REQUEST_INVALID", "a local media item needs `path`")
                    }),
                "public_url" => map
                    .get("url")
                    .and_then(Value::as_str)
                    .map(MediaSource::public_url)
                    .ok_or_else(|| {
                        JobFailure::new(
                            "JOB_REQUEST_INVALID",
                            "a public_url media item needs `url`",
                        )
                    }),
                other => Err(JobFailure::new(
                    "JOB_REQUEST_INVALID",
                    format!("`{other}` is not a media kind; choose local or public_url"),
                )),
            }
        }
        other => Err(JobFailure::new(
            "JOB_REQUEST_INVALID",
            format!("a media item must be a path string or an object, got {other}"),
        )),
    }
}

fn parse_target(value: &Value) -> Result<PublishTarget, JobFailure> {
    match value {
        Value::String(name) => Ok(PublishTarget::new(name.clone())),
        Value::Object(map) => {
            let destination = map
                .get("destination")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    JobFailure::new("JOB_REQUEST_INVALID", "a target object needs `destination`")
                })?;
            let mut target = PublishTarget::new(destination);
            if let Some(caption) = map.get("caption").and_then(Value::as_str) {
                target = target.with_caption(caption);
            }
            if let Some(visibility) = map.get("visibility").and_then(Value::as_str) {
                target = target.with_visibility(visibility);
            }
            Ok(target)
        }
        other => Err(JobFailure::new(
            "JOB_REQUEST_INVALID",
            format!("a target must be a destination name or an object, got {other}"),
        )),
    }
}

fn required_id(arguments: &Value) -> Result<String, JobFailure> {
    arguments
        .get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| JobFailure::new("JOB_REQUEST_INVALID", "`job_id` is required"))
}

fn created_payload(context: &JobContext<'_>, job: &Job, validation: &request::Validation) -> Value {
    let mut payload = job_payload(context, job);
    if let Value::Object(map) = &mut payload {
        map.insert(
            "rejected".to_string(),
            Value::Array(
                validation
                    .rejected
                    .iter()
                    .map(|row| {
                        let mut entry = Map::new();
                        entry.insert("destination".to_string(), json!(row.destination));
                        entry.insert("refusal".to_string(), refusal_value(&row.refusal));
                        Value::Object(entry)
                    })
                    .collect(),
            ),
        );
    }
    payload
}

/// The job document plus its cap verdict.
fn job_payload(context: &JobContext<'_>, job: &Job) -> Value {
    let mut payload = Map::new();
    payload.insert("ok".to_string(), Value::Bool(true));
    payload.insert("job".to_string(), job_value(job));
    payload.insert("caps".to_string(), caps_value(context, job));
    Value::Object(payload)
}

fn job_value(job: &Job) -> Value {
    let mut map = Map::new();
    map.insert("id".to_string(), json!(job.id));
    map.insert("state".to_string(), json!(job.state.as_str()));
    map.insert("created_ms".to_string(), json!(job.created_ms));
    map.insert("updated_ms".to_string(), json!(job.updated_ms));
    if let Some(at) = job.scheduled_for_ms {
        map.insert("scheduled_for_ms".to_string(), json!(at));
    }
    if let Some(reason) = &job.wait_reason {
        map.insert("wait_reason".to_string(), json!(reason));
    }
    map.insert("content".to_string(), content_value(&job.request.content));
    map.insert(
        "targets".to_string(),
        Value::Array(
            job.accepted
                .iter()
                .map(|target| {
                    let mut entry = Map::new();
                    entry.insert("destination".to_string(), json!(target.destination));
                    entry.insert("caption".to_string(), json!(target.caption));
                    entry.insert("route".to_string(), json!(target.route));
                    if let Some(level) = &target.visibility {
                        entry.insert("visibility".to_string(), json!(level));
                    }
                    if !target.advisories.is_empty() {
                        entry.insert("advisories".to_string(), json!(target.advisories));
                    }
                    Value::Object(entry)
                })
                .collect(),
        ),
    );
    map.insert(
        "outcomes".to_string(),
        Value::Array(job.outcomes.iter().map(outcome_value).collect()),
    );
    map.insert("pending".to_string(), json!(job.pending_destinations()));
    Value::Object(map)
}

fn content_value(content: &Content) -> Value {
    let mut map = Map::new();
    map.insert(
        "content_type".to_string(),
        json!(content.content_type.as_str()),
    );
    map.insert("caption".to_string(), json!(content.caption));
    map.insert(
        "media".to_string(),
        Value::Array(
            content
                .media
                .iter()
                .map(|source| match source {
                    MediaSource::Local { path } => json!({"kind": "local", "path": path}),
                    MediaSource::PublicUrl { url } => json!({"kind": "public_url", "url": url}),
                })
                .collect(),
        ),
    );
    Value::Object(map)
}

fn outcome_value(outcome: &TargetOutcome) -> Value {
    let mut map = Map::new();
    map.insert("destination".to_string(), json!(outcome.destination));
    map.insert("settled_ms".to_string(), json!(outcome.settled_ms));
    if let Some(evidence) = &outcome.evidence {
        map.insert("evidence".to_string(), evidence_value(evidence));
    }
    if let Some(error) = &outcome.error {
        map.insert("error".to_string(), error_value(error));
    }
    Value::Object(map)
}

fn evidence_value(evidence: &PublishEvidence) -> Value {
    match evidence {
        PublishEvidence::Published {
            destination,
            post_id,
            url,
        } => {
            let mut map = Map::new();
            map.insert("kind".to_string(), json!("published"));
            map.insert("destination".to_string(), json!(destination));
            map.insert("post_id".to_string(), json!(post_id));
            if let Some(url) = url {
                map.insert("url".to_string(), json!(url));
            }
            Value::Object(map)
        }
        PublishEvidence::SubmittedUnconfirmed {
            destination,
            detail,
        } => json!({
            "kind": "submitted_unconfirmed",
            "destination": destination,
            "detail": detail,
        }),
    }
}

fn error_value(error: &PlatformError) -> Value {
    let mut map = Map::new();
    map.insert("destination".to_string(), json!(error.destination));
    if let Some(code) = &error.code {
        map.insert("code".to_string(), json!(code));
    }
    map.insert("message".to_string(), json!(error.message));
    map.insert("retryable".to_string(), json!(error.retryable));
    Value::Object(map)
}

fn refusal_value(refusal: &request::Refusal) -> Value {
    json!({
        "code": refusal.code,
        "destination": refusal.destination,
        "message": refusal.message,
    })
}

/// The cap verdict for every destination the job still has to publish.
///
/// A settled destination is not asked about: it already spent (or did not spend)
/// its slot. A destination with no `xpst-limits` row (a third-party plugin) is
/// reported as `unknown` rather than guessed at.
fn caps_value(context: &JobContext<'_>, job: &Job) -> Value {
    let ledger = context.ledger();
    let mut rows = Vec::new();
    for destination in job.pending_destinations() {
        let Some(platform) = Platform::parse(destination) else {
            rows.push(json!({
                "destination": destination,
                "verdict": "unknown",
                "reason": "no rate envelope is declared for this destination",
            }));
            continue;
        };
        let publishes = ledger.publishes_for(destination).unwrap_or_default();
        let request = CapRequest::new(platform, context.now_ms)
            .with_configured_cap(context.configured_cap(destination));
        let decision = caps::evaluate(&request, &publishes);
        rows.push(match decision {
            caps::CapDecision::Allow { used, cap } => json!({
                "destination": destination,
                "verdict": "allow",
                "used": used,
                "cap": cap,
            }),
            caps::CapDecision::Defer {
                until_ms,
                used,
                cap,
                reason,
            } => json!({
                "destination": destination,
                "verdict": "defer",
                "used": used,
                "cap": cap,
                "until_ms": until_ms,
                "reason": reason,
            }),
        });
    }
    Value::Array(rows)
}

/// The destination list a caller may name, for the tool's schema and its error
/// sentences. Derived from the capability table, never a second literal.
#[must_use]
pub fn destination_names() -> Vec<&'static str> {
    xpst_core::content::PUBLISH_DESTINATIONS.to_vec()
}

/// True when `destination` is a publishing destination xPST knows.
///
/// The capability table is the authority, so this asks it rather than a second
/// literal list.
#[must_use]
pub fn is_known_destination(destination: &str) -> bool {
    content_profile(destination).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_action_list_is_the_documented_one() {
        assert_eq!(ACTIONS, ["create", "status", "list", "cancel"]);
    }

    #[test]
    fn destination_names_are_the_capability_tables() {
        assert_eq!(
            destination_names(),
            xpst_core::content::PUBLISH_DESTINATIONS.to_vec()
        );
        assert!(is_known_destination("x"));
        assert!(!is_known_destination("myspace"));
    }

    #[test]
    fn a_missing_content_is_a_named_refusal() {
        let failure = parse_request(&json!({"targets": ["x"]})).unwrap_err();
        assert_eq!(failure.code, "JOB_REQUEST_INVALID");
        assert!(failure.message.contains("content"));
    }

    #[test]
    fn an_unknown_schedule_mode_is_refused() {
        let failure = parse_request(&json!({
            "content": {"content_type": "text", "caption": "hi"},
            "targets": ["x"],
            "schedule": {"mode": "whenever"},
        }))
        .unwrap_err();
        assert!(failure.message.contains("whenever"));
    }

    #[test]
    fn a_media_item_may_be_a_path_or_an_object() {
        let request = parse_request(&json!({
            "content": {
                "content_type": "video",
                "caption": "hi",
                "media": ["/tmp/clip.mp4", {"kind": "public_url", "url": "https://example.com/c.mp4"}],
            },
            "targets": ["x"],
        }))
        .unwrap();
        assert_eq!(request.content.media.len(), 2);
        assert_eq!(
            request.content.media[0],
            MediaSource::local("/tmp/clip.mp4")
        );
        assert_eq!(
            request.content.media[1],
            MediaSource::public_url("https://example.com/c.mp4")
        );
    }

    #[test]
    fn a_target_object_carries_its_overrides() {
        let request = parse_request(&json!({
            "content": {"content_type": "text", "caption": "hi"},
            "targets": [{"destination": "x", "caption": "short", "visibility": "public"}],
        }))
        .unwrap();
        assert_eq!(request.targets[0].caption.as_deref(), Some("short"));
        assert_eq!(request.targets[0].visibility.as_deref(), Some("public"));
    }
}
