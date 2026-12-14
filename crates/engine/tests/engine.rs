#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    FakeRelay, FakeStripe, Recorder, StaticConfig, engine_with_observer, engine_with_relay, key,
};
use ductkit_engine::{
    ApiVersion, CancellationToken, Config, ConfigProvider, Engine, Event, Observer, StopReason,
    StripeApi, StripeRequest, StripeResponse, async_trait, watch,
};

/// The `Started` and `Stopped` events that the recorder holds, oldest first. The other events
/// (of the supervisor and of the health child of the relay) have tests of their own.
fn lifecycle(recorder: &Recorder) -> Vec<Event> {
    recorder
        .events()
        .into_iter()
        .filter(|event| matches!(event, Event::Started | Event::Stopped { .. }))
        .collect()
}

fn engine(recorder: Recorder) -> Engine {
    engine_with_relay(recorder, FakeRelay::new(key(1)))
}

/// Design section 8.3, engine test 1: `start` sends `Started`, then
/// `Stopped { reason: Cancelled }`, and returns `Ok(())` after a cancel.
#[tokio::test(start_paused = true)]
async fn start_sends_started_then_stopped_and_returns_ok_after_a_cancel() {
    let recorder = Recorder::default();
    let engine = engine(recorder.clone());
    let cancel = CancellationToken::new();

    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.start(cancel).await }
    });

    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(!task.is_finished(), "start returned before the cancel");
    assert_eq!(lifecycle(&recorder), [Event::Started]);

    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("start did not return after the cancel")
        .unwrap();
    assert!(result.is_ok(), "start returned {result:?}");
    assert_eq!(
        lifecycle(&recorder),
        [
            Event::Started,
            Event::Stopped {
                reason: StopReason::Cancelled
            }
        ]
    );
}

/// An observer that waits `delay` before it records each event.
struct Slow {
    recorder: Recorder,
    delay: Duration,
}

#[async_trait]
impl Observer<Event> for Slow {
    async fn observe(&self, event: Event) {
        tokio::time::sleep(self.delay).await;
        self.recorder.observe(event).await;
    }
}

/// Design section 8.3, engine test 2: when `start` returns, the observer has each event,
/// with no step of the host (no flush, no drain).
///
/// Both events use `send_and_wait`, so the order of the events cannot show a missing
/// `drain.wait()`. The test checks the drain in another way: the queue task holds a clone
/// of the observer, and `Drain::wait` waits until that task has ended. So when `start`
/// returns, the test holds the only clone.
#[tokio::test(start_paused = true)]
async fn when_start_returns_the_observer_has_each_event_with_no_step_of_the_host() {
    let recorder = Recorder::default();
    let observer = Arc::new(Slow {
        recorder: recorder.clone(),
        delay: Duration::from_secs(1),
    });
    let engine = engine_with_observer(observer.clone(), FakeRelay::new(key(1)));
    let cancel = CancellationToken::new();
    let canceller = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            cancel.cancel();
        }
    });

    engine.start(cancel).await.expect("start failed");
    assert_eq!(
        Arc::strong_count(&observer),
        1,
        "the queue task still runs after start returned"
    );
    assert_eq!(
        lifecycle(&recorder),
        [
            Event::Started,
            Event::Stopped {
                reason: StopReason::Cancelled
            }
        ]
    );
    canceller.await.unwrap();
}

/// An observer that records each event, and waits `delay` before it records `Stopped`.
struct SlowStopped {
    recorder: Recorder,
    delay: Duration,
}

#[async_trait]
impl Observer<Event> for SlowStopped {
    async fn observe(&self, event: Event) {
        if matches!(event, Event::Stopped { .. }) {
            tokio::time::sleep(self.delay).await;
        }
        self.recorder.observe(event).await;
    }
}

/// Design section 8.3, engine test 3: with an observer that is slow to write `Stopped`,
/// `start` returns only after the write.
#[tokio::test(start_paused = true)]
async fn start_returns_only_after_a_slow_observer_writes_stopped() {
    let recorder = Recorder::default();
    let delay = Duration::from_secs(300);
    let observer = Arc::new(SlowStopped {
        recorder: recorder.clone(),
        delay,
    });
    let engine = engine_with_observer(observer, FakeRelay::new(key(1)));
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.start(cancel).await }
    });
    recorder.wait_for(1).await;

    let before = tokio::time::Instant::now();
    cancel.cancel();
    tokio::time::sleep(delay - Duration::from_secs(1)).await;
    assert!(
        !task.is_finished(),
        "start returned before the observer wrote Stopped"
    );
    assert_eq!(lifecycle(&recorder), [Event::Started]);

    task.await.unwrap().expect("start failed");
    assert!(before.elapsed() >= delay);
    assert_eq!(
        lifecycle(&recorder),
        [
            Event::Started,
            Event::Stopped {
                reason: StopReason::Cancelled
            }
        ]
    );
}

/// Design section 8.3, engine test 4: a token that is already cancelled still gives
/// `Started` and `Stopped`.
#[tokio::test(start_paused = true)]
async fn a_token_that_is_already_cancelled_still_gives_started_and_stopped() {
    let recorder = Recorder::default();
    let engine = engine(recorder.clone());
    let cancel = CancellationToken::new();
    cancel.cancel();

    tokio::time::timeout(Duration::from_secs(5), engine.start(cancel))
        .await
        .expect("start did not return")
        .expect("start failed");
    assert_eq!(
        lifecycle(&recorder),
        [
            Event::Started,
            Event::Stopped {
                reason: StopReason::Cancelled
            }
        ]
    );
}

#[tokio::test]
async fn the_traits_can_be_used_as_trait_objects_in_spawned_tasks() {
    let config: Arc<dyn ConfigProvider> =
        Arc::new(StaticConfig(watch::Sender::new(Config::default())));
    let fake = FakeStripe::new(StripeResponse {
        status: http::StatusCode::OK,
        headers: http::HeaderMap::new(),
        body: bytes::Bytes::from_static(br#"{"id":"cus_1"}"#),
    });
    let stripe: Arc<dyn StripeApi> = Arc::new(fake.clone());
    let recorder = Recorder::default();
    let observer: Arc<dyn Observer<Event>> = Arc::new(recorder.clone());

    tokio::spawn(async move {
        assert_eq!(*config.subscribe().await.borrow(), Config::default());
        let response = stripe
            .send(StripeRequest::new(
                http::Method::GET,
                "/v1/customers/cus_1",
                ApiVersion::Endive,
            ))
            .await
            .unwrap();
        assert_eq!(response.status, http::StatusCode::OK);
        assert_eq!(&response.body[..], br#"{"id":"cus_1"}"#);
        observer.observe(Event::Started).await;
    })
    .await
    .unwrap();

    assert_eq!(recorder.events(), [Event::Started]);
}

#[test]
fn a_new_request_has_no_account_no_headers_and_no_body() {
    let request = StripeRequest::new(
        http::Method::GET,
        "/v1/events?limit=100",
        ApiVersion::Dahlia,
    );
    assert_eq!(request.method, http::Method::GET);
    assert_eq!(request.path, "/v1/events?limit=100");
    assert_eq!(request.version, ApiVersion::Dahlia);
    assert_eq!(request.account, None);
    assert!(request.headers.is_empty());
    assert!(request.body.is_empty());
}

#[tokio::test]
async fn the_adapter_receives_the_request_that_the_engine_makes() {
    let fake = FakeStripe::new(StripeResponse {
        status: http::StatusCode::OK,
        headers: http::HeaderMap::new(),
        body: bytes::Bytes::new(),
    });
    let mut request = StripeRequest::new(http::Method::POST, "/v1/customers", ApiVersion::Acacia);
    request.account = Some("acct_123".to_owned());
    request
        .headers
        .insert("idempotency-key", http::HeaderValue::from_static("key-1"));
    request.body = bytes::Bytes::from_static(b"name=Ada");

    fake.send(request.clone()).await.unwrap();

    assert_eq!(fake.requests(), [request]);
}

/// An observer that records each event, and holds `Started` until the test opens it.
struct HoldStarted {
    recorder: Recorder,
    open: watch::Sender<bool>,
}

#[async_trait]
impl Observer<Event> for HoldStarted {
    async fn observe(&self, event: Event) {
        let held = event == Event::Started;
        self.recorder.observe(event).await;
        if held {
            let _ = self.open.subscribe().wait_for(|open| *open).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn start_does_not_continue_until_the_observer_returns_from_started() {
    let recorder = Recorder::default();
    let observer = Arc::new(HoldStarted {
        recorder: recorder.clone(),
        open: watch::Sender::new(false),
    });
    let engine = engine_with_observer(observer.clone(), FakeRelay::new(key(1)));
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.start(cancel).await }
    });

    recorder.wait_for(1).await;
    cancel.cancel();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !task.is_finished(),
        "start returned before the observer returned from Started"
    );
    assert_eq!(lifecycle(&recorder), [Event::Started]);

    observer.open.send_replace(true);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("start did not return")
        .unwrap()
        .expect("start failed");
    assert_eq!(
        lifecycle(&recorder),
        [
            Event::Started,
            Event::Stopped {
                reason: StopReason::Cancelled
            }
        ]
    );
}
