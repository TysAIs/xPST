//! Wire-level tests for C-04 (M1.3 chunk 2): once the final byte is on the
//! wire, a lost final-chunk response or any finalise failure settles
//! Unconfirmed after one reconciler probe — never a second `videos.insert`.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use xpst_core::envelope::VideoMode;
use xpst_provider_youtube::capability::SHORTS_CHUNK_BYTES;
use xpst_provider_youtube::token::{AccessToken, TokenError, TokenSource};
use xpst_provider_youtube::transport::{
    HttpRequest, HttpResponse, MemoryMedia, Method, Transport, TransportError,
};
use xpst_provider_youtube::upload::{
    ReconcileRequest, ReconcileVerdict, Reconciler, RetryPolicy, Sleeper, UploadPlan, Uploader,
    VideoMetadata, CODE_UPLOAD_UNCONFIRMED,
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
        self.sent.lock().unwrap().clone()
    }
    fn inserts(&self) -> usize {
        self.requests()
            .iter()
            .filter(|r| r.method == Method::Post)
            .count()
    }
}
impl Transport for FakeTransport {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, TransportError>> + Send {
        self.sent.lock().unwrap().push(request);
        let next = self
            .script
            .lock()
            .unwrap()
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
        self.slept.lock().unwrap().clone()
    }
}
impl Sleeper for RecordingSleeper {
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + Send {
        self.slept.lock().unwrap().push(d);
        async {}
    }
}

#[derive(Debug)]
struct ScriptedReconciler {
    verdict: ReconcileVerdict,
    asked: Mutex<Vec<(u64, u64)>>,
}
impl ScriptedReconciler {
    fn new(verdict: ReconcileVerdict) -> Self {
        Self {
            verdict,
            asked: Mutex::new(Vec::new()),
        }
    }
    fn asked(&self) -> Vec<(u64, u64)> {
        self.asked.lock().unwrap().clone()
    }
}
impl Reconciler for ScriptedReconciler {
    async fn reconcile(&self, request: &ReconcileRequest<'_>) -> ReconcileVerdict {
        self.asked
            .lock()
            .unwrap()
            .push((request.bytes_submitted, request.total_bytes));
        self.verdict.clone()
    }
}

struct FixedToken(Result<AccessToken, TokenError>);
impl TokenSource for FixedToken {
    fn access_token(&self) -> impl Future<Output = Result<AccessToken, TokenError>> + Send {
        let v = self.0.clone();
        async move { v }
    }
}
fn block_on<F: Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(f)
}
fn valid_token() -> FixedToken {
    FixedToken(Ok(AccessToken::new("ya29.test", Some(1_800_000_000))))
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
            .with_body(format!(r#"{{"kind":"youtube#video","id":"{id}"}}"#).into_bytes()),
    )
}
fn plan(total: u64) -> UploadPlan {
    UploadPlan::new(
        VideoMode::Shorts,
        VideoMetadata::from_caption("A test video", VideoMode::Shorts).expect("caption fits"),
        total,
    )
    .expect("plan builds")
}
fn fast_policy() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(10),
        max_retry_after: Duration::from_secs(300),
    }
}

#[test]
fn final_chunk_transport_error_is_unconfirmed_and_never_a_second_insert() {
    let total = SHORTS_CHUNK_BYTES;
    let transport = FakeTransport::scripted(vec![
        initiated(),
        Replay::Failure(TransportError::network("connection reset by peer")),
    ]);
    let sleeper = RecordingSleeper::default();
    let reconciler = ScriptedReconciler::new(ReconcileVerdict::Unknown {
        detail: "probe found nothing conclusive".into(),
    });
    let token = valid_token();
    let media = MemoryMedia::zeroed(total);
    let plan = plan(total);
    let uploader = Uploader::new(&transport, &token, &sleeper)
        .with_reconciler(&reconciler)
        .with_policy(fast_policy());

    let failure = block_on(uploader.upload(&media, &plan)).expect_err("unconfirmed");
    assert!(failure.unconfirmed(), "{failure:?}");
    assert_eq!(failure.code, CODE_UPLOAD_UNCONFIRMED);
    assert!(
        failure.status.is_none(),
        "no response arrived, so no status may be quoted"
    );
    assert_eq!(
        transport.requests().len(),
        2,
        "initiation + the final chunk, nothing re-sent"
    );
    assert_eq!(transport.inserts(), 1, "no second videos.insert");
    assert!(
        reconciler.asked().is_empty(),
        "the provider never probes: the caller reconcile path asks exactly once"
    );
    assert!(
        sleeper.slept().is_empty(),
        "unconfirmed never sleep-retries"
    );
}

#[test]
fn finalise_5xx_is_unconfirmed_and_never_a_second_insert() {
    let total = SHORTS_CHUNK_BYTES;
    let transport = FakeTransport::scripted(vec![
        initiated(),
        incomplete("bytes=0-262143"),
        Replay::Response(HttpResponse::new(503).with_body(b"backend error".to_vec())),
    ]);
    let sleeper = RecordingSleeper::default();
    let reconciler = ScriptedReconciler::new(ReconcileVerdict::Unknown {
        detail: "probe inconclusive".into(),
    });
    let token = valid_token();
    let media = MemoryMedia::zeroed(total);
    let plan = plan(total);
    let uploader = Uploader::new(&transport, &token, &sleeper)
        .with_reconciler(&reconciler)
        .with_policy(fast_policy());

    let failure = block_on(uploader.upload(&media, &plan)).expect_err("unconfirmed");
    assert!(failure.unconfirmed(), "{failure:?}");
    assert_eq!(failure.code, CODE_UPLOAD_UNCONFIRMED);
    assert_eq!(
        failure.status,
        Some(503),
        "a received status is a fact and is quoted"
    );
    assert_eq!(
        transport.requests().len(),
        3,
        "initiation, chunk, finalise — no retry"
    );
    assert_eq!(transport.inserts(), 1);
    assert!(
        reconciler.asked().is_empty(),
        "probe is the caller path, not this layer"
    );
    assert!(sleeper.slept().is_empty());
}

#[test]
fn finalise_truncated_2xx_is_unconfirmed_and_never_a_second_insert() {
    let total = SHORTS_CHUNK_BYTES;
    let transport = FakeTransport::scripted(vec![
        initiated(),
        incomplete("bytes=0-262143"),
        Replay::Response(
            HttpResponse::new(200).with_body(br#"{"kind":"youtube#video","id":"trunc"#.to_vec()),
        ),
    ]);
    let sleeper = RecordingSleeper::default();
    let reconciler = ScriptedReconciler::new(ReconcileVerdict::NotPublished);
    let token = valid_token();
    let media = MemoryMedia::zeroed(total);
    let plan = plan(total);
    let uploader = Uploader::new(&transport, &token, &sleeper)
        .with_reconciler(&reconciler)
        .with_policy(fast_policy());

    let failure = block_on(uploader.upload(&media, &plan)).expect_err("unconfirmed");
    assert!(failure.unconfirmed(), "{failure:?}");
    assert_eq!(failure.code, CODE_UPLOAD_UNCONFIRMED);
    assert_eq!(
        transport.inserts(),
        1,
        "no re-insert after the final byte, whatever a later probe finds"
    );
    assert!(reconciler.asked().is_empty());
}

#[test]
fn a_supplied_reconciler_is_not_consumed_by_the_provider_layer() {
    // Even with a reconciler that would report Published, the provider
    // settles Unconfirmed and does not ask it: xpst-publish owns the probe
    // and asks exactly once when its reconcile path runs.
    let total = SHORTS_CHUNK_BYTES;
    let transport = FakeTransport::scripted(vec![
        initiated(),
        Replay::Failure(TransportError::network("reset")),
    ]);
    let sleeper = RecordingSleeper::default();
    let reconciler = ScriptedReconciler::new(ReconcileVerdict::Published {
        video_id: "probe00001".into(),
    });
    let token = valid_token();
    let media = MemoryMedia::zeroed(total);
    let plan = plan(total);
    let uploader = Uploader::new(&transport, &token, &sleeper)
        .with_reconciler(&reconciler)
        .with_policy(fast_policy());

    let failure = block_on(uploader.upload(&media, &plan)).expect_err("unconfirmed at this layer");
    assert!(failure.unconfirmed(), "{failure:?}");
    assert!(
        reconciler.asked().is_empty(),
        "provider must not double-probe"
    );
    assert_eq!(transport.inserts(), 1);
}
#[test]
fn a_5xx_on_a_non_final_chunk_still_retries_inside_the_same_session() {
    let total = 2 * SHORTS_CHUNK_BYTES;
    let transport = FakeTransport::scripted(vec![
        initiated(),
        Replay::Response(HttpResponse::new(503).with_body(b"backend error".to_vec())),
        incomplete("bytes=0-262143"),
        created("after5xx01"),
    ]);
    let sleeper = RecordingSleeper::default();
    let token = valid_token();
    let media = MemoryMedia::zeroed(total);
    let plan = plan(total);
    let uploader = Uploader::new(&transport, &token, &sleeper).with_policy(fast_policy());

    let outcome = block_on(uploader.upload(&media, &plan)).expect("mid-upload 5xx retries");
    assert_eq!(outcome.video_id, "after5xx01");
    assert_eq!(
        transport.inserts(),
        1,
        "the retry stayed inside the one session"
    );
}
