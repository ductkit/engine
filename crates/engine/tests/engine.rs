mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeRelay, FakeStripe, Recorder, StaticConfig, engine_with_relay, key};
use ductkit_engine::{
    ApiVersion, CancellationToken, Config, ConfigProvider, Engine, Event, Observer, StripeApi,
    StripeRequest, StripeResponse, watch,
};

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
    assert_eq!(recorder.events(), [Event::Started, Event::Stopped]);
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
    let observer: Arc<dyn Observer> = Arc::new(recorder.clone());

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
