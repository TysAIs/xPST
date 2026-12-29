//! M1.3 chunk 3 (C3) retry fixes, driven against a scripted FakeTransport.
//! Offline only: no socket is opened and the sleeper never spends a delay.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use xpst_core::envelope::VideoMode;
use xpst_provider_youtube::token::{AccessToken, TokenError, TokenSource};
use xpst_provider_youtube::transport::{
    HttpRequest, HttpResponse, MemoryMedia, Transport, TransportError,
};
use xpst_provider_youtube::upload::{
    RetryPolicy, Sleeper, UploadPlan, Uploader, VideoMetadata, CODE_PROTOCOL_ERROR,
    CODE_RATE_LIMITED,
};

#[derive(Debug)]
enum Replay {
    Response(HttpResponse),
    Failure(TransportError),
}

#[derive(Default)]
struct FakeTransport {
    script: Mutex<VecDeque<Replay>>,
    sent: Mutex<Vec<HttpRequest>>,
}

impl FakeTransport {
    fn scripted(steps: Vec<Replay>) -> Self {
        Self {
            script: Mutex::new(steps.into()),
            sent: Mutex::new(Vec::new()),
        }
    }
    fn requests(&self) -> Vec<HttpRequest> {
        self.sent.lock().expect("transport lock").clone()
    }
}

impl Transport for FakeTransport {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, TransportError>> + Send {
        self.sent.lock().expect("transport lock").push(request);
        let next = self
            .script
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or_else(|| Replay::Failure(TransportError::fatal("script exhausted")));
        async move {
            match next {
                Replay::Response(r) => Ok(r),
                Replay::Failure(e) => Err(e),
            }
        }
    }
}

#[derive(Default)]
struct RecordingSleeper {
    slept: Mutex<Vec<Duration>>,
}
impl RecordingSleeper {
    fn slept(&self) -> Vec<Duration> {
        self.slept.lock().expect("sleeper lock").clone()
    }
}
impl Sleeper for RecordingSleeper {
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send {
        self.slept.lock().expect("sleeper lock").push(duration);
        async {}
    }
}

struct FixedToken(Result<AccessToken, TokenError>);
impl TokenSource for FixedToken {
    fn access_token(&self) -> impl Future<Output = Result<AccessToken, TokenError>> + Send {
        let value = self.0.clone();
        async move { value }
    }
}
fn valid_token() -> FixedToken {
    FixedToken(Ok(AccessToken::new("ya29.test", Some(1_800_000_000))))
}

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime")
        .block_on(future)
}

const SESSION: &str = "https://upload.example/videos?uploadType=resumable&upload_id=S1";
fn initiated() -> Replay {
    Replay::Response(HttpResponse::new(200).with_header("Location", SESSION))
}
fn incomplete(range: &str) -> Replay {
    Replay::Response(HttpResponse::new(308).with_header("Range", range))
}
fn created(id: &str) -> Replay {
    Replay::Response(
        HttpResponse::new(200)
            .with_header("Content-Type", "application/json")
            .with_body(format!(r#"{{"kind":"youtube#video","id":"{id}"}}"#).into_bytes()),
    )
}
fn throttled(retry_after: &str) -> Replay {
    Replay::Response(HttpResponse::new(429).with_header("Retry-After", retry_after))
}

fn fast_policy() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(10),
        max_retry_after: Duration::from_secs(300),
    }
}

fn plan(total: u64) -> UploadPlan {
    UploadPlan::new(
        VideoMode::Long,
        VideoMetadata::from_caption("A test video", VideoMode::Long).expect("caption fits"),
        total,
    )
    .expect("plan builds")
    .with_chunk_size(256 * 1024)
    .expect("aligned chunk size")
}

#[test]
fn backoff_is_jittered_within_bounds_and_varies() {
    let policy = RetryPolicy {
        max_attempts: 5,
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_secs(10),
        max_retry_after: Duration::from_secs(300),
    };
    let mut seen = std::collections::HashSet::new();
    for _ in 0..64 {
        let delay = policy.backoff(2);
        assert!(
            delay >= Duration::from_millis(150),
            "jitter never below exp - 25%: {delay:?}"
        );
        assert!(
            delay <= Duration::from_millis(250),
            "jitter capped at exp + 25%: {delay:?}"
        );
        seen.insert(delay);
    }
    assert!(
        seen.len() > 1,
        "jitter must vary across calls, got {seen:?}"
    );
    assert_eq!(
        policy.backoff(60),
        Duration::from_secs(10),
        "cap is exact, jitter never exceeds max_delay"
    );
}

#[test]
fn retry_after_zero_is_floored_to_backoff_not_slept_as_zero() {
    let total = 1024u64;
    let transport =
        FakeTransport::scripted(vec![initiated(), throttled("0"), created("floored001")]);
    let sleeper = RecordingSleeper::default();
    let token = valid_token();
    let media = MemoryMedia::zeroed(total);
    let uploader = Uploader::new(&transport, &token, &sleeper).with_policy(fast_policy());
    let outcome = block_on(uploader.upload(&media, &plan(total))).expect("retry succeeds");
    assert_eq!(outcome.video_id, "floored001");
    let slept = sleeper.slept();
    assert_eq!(slept.len(), 1);
    // Chunk 3b: the floor is the jittered backoff, and the +/-25% band
    // puts the 1 ms base in [0.75 ms, 1.25 ms] -- never zero.
    assert!(
        slept[0] >= Duration::from_micros(750),
        "Retry-After: 0 floored to backoff, got {:?}",
        slept[0]
    );
}

#[test]
fn the_final_retry_after_is_preserved_when_the_budget_runs_out() {
    let total = 1024u64;
    let transport = FakeTransport::scripted(vec![initiated(), throttled("7"), throttled("9")]);
    let sleeper = RecordingSleeper::default();
    let token = valid_token();
    let media = MemoryMedia::zeroed(total);
    let policy = RetryPolicy {
        max_attempts: 2,
        ..fast_policy()
    };
    let uploader = Uploader::new(&transport, &token, &sleeper).with_policy(policy);
    let failure = block_on(uploader.upload(&media, &plan(total))).expect_err("budget exhausted");
    assert_eq!(failure.code, CODE_RATE_LIMITED);
    assert_eq!(
        failure.retry_after,
        Some(Duration::from_secs(9)),
        "the LAST Retry-After survives exhaustion"
    );
    assert_eq!(sleeper.slept(), vec![Duration::from_secs(7)]);
}

#[test]
fn repeated_308_rewinds_are_bounded_and_give_up() {
    let total = 512 * 1024u64;
    // Chunk 3b (H-05): rewinds run on their own MAX_REWINDS = 5 budget,
    // not the shared failures budget (this policy's max_attempts is 3, so
    // the old shared counter would have given up two rewinds earlier).
    let transport = FakeTransport::scripted(vec![
        initiated(),
        incomplete("bytes=0-262143"),
        incomplete("bytes=0-131071"),
        incomplete("bytes=0-65535"),
        incomplete("bytes=0-32767"),
        incomplete("bytes=0-16383"),
        incomplete("bytes=0-8191"),
        incomplete("bytes=0-4095"),
    ]);
    let sleeper = RecordingSleeper::default();
    let token = valid_token();
    let media = MemoryMedia::zeroed(total);
    let uploader = Uploader::new(&transport, &token, &sleeper).with_policy(fast_policy());
    let failure = block_on(uploader.upload(&media, &plan(total))).expect_err("rewinds are bounded");
    assert_eq!(failure.code, CODE_PROTOCOL_ERROR);
    assert!(failure.message.contains("rewound"), "{}", failure.message);
    assert_eq!(
        transport.requests().len(),
        8,
        "initiation + progress + 6 rewinds (the 6th trips MAX_REWINDS = 5)"
    );
}

#[test]
fn h10_caption_metadata_carries_no_fabricated_tags() {
    let long =
        VideoMetadata::from_caption("plain title\nplain body", VideoMode::Long).expect("fits");
    assert!(
        long.tags.is_empty(),
        "no tags the user never wrote: {:?}",
        long.tags
    );
    let shorts =
        VideoMetadata::from_caption("plain title\nplain body", VideoMode::Shorts).expect("fits");
    assert_eq!(
        shorts.tags,
        vec!["Shorts".to_owned()],
        "only the classification tag: {:?}",
        shorts.tags
    );
}
