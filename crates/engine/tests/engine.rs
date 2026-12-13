mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeRelay, FakeStripe, Recorder, StaticConfig, engine_with_relay, key};
use ductkit_engine::{
    ApiVersion, CancellationToken, Config, ConfigProvider, Engine, Event, Observer, StopReason,
    StripeApi, StripeRequest, StripeResponse, watch,
};
use ductkit_engine::{Emitter, Relay, RelayEvent, async_trait};

fn engine(recorder: Recorder) -> Engine {
    engine_with_relay(recorder, FakeRelay::new(key(1)))
}

#[tokio::test]
async fn start_runs_until_cancelled_and_reports_start_and_stop() {
    let recorder = Recorder::default();
    let engine = Arc::new(engine(recorder.clone()));
    let cancel = CancellationToken::new();

    let task = tokio::spawn({
        let engine = engine.clone();
        let cancel = cancel.clone();
        async move { engine.start(cancel).await }
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!task.is_finished(), "start returned before cancellation");
    assert_eq!(recorder.events(), [Event::Started]);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("start did not return after cancellation")
        .unwrap();
    assert_eq!(
        recorder.events(),
        [
            Event::Started,
            Event::Stopped {
                reason: StopReason::Cancelled
            }
        ]
    );
}

#[tokio::test]
async fn start_returns_after_the_observer_has_started_and_stopped_with_no_flush() {
    let recorder = Recorder::default();
    let engine = engine(recorder.clone());
    let cancel = CancellationToken::new();
    cancel.cancel();

    // The token is already cancelled, so `start` sends both events and returns.
    tokio::time::timeout(Duration::from_secs(5), engine.start(cancel))
        .await
        .expect("start did not return");
    assert_eq!(
        recorder.events(),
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
    let (events, _drain) = Emitter::new(observer.clone() as Arc<dyn Observer<Event>>);
    let relay: Arc<dyn Relay> = FakeRelay::new(key(1));
    let engine = Engine::new(
        Arc::new(StaticConfig(watch::Sender::new(Config::default()))),
        events.clone(),
        relay,
        Arc::new(FakeStripe::new(StripeResponse {
            status: http::StatusCode::OK,
            headers: http::HeaderMap::new(),
            body: bytes::Bytes::new(),
        })),
    );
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
    assert_eq!(recorder.events(), [Event::Started]);
    // While `start` waits for Started, it does not put Stopped in the queue. So this marker
    // goes to the observer before Stopped.
    let marker = Event::Relay(RelayEvent::ConnectFailed {
        error: "marker".to_owned(),
    });
    events.send(marker.clone());

    observer.open.send_replace(true);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("start did not return")
        .unwrap();
    assert_eq!(
        recorder.events(),
        [
            Event::Started,
            marker,
            Event::Stopped {
                reason: StopReason::Cancelled
            }
        ]
    );
}
