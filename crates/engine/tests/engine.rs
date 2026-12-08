mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeRelay, Recorder, StaticConfig, StaticSecrets, engine_with_relay, key};
use ductkit_engine::{
    CancellationToken, Config, ConfigProvider, Engine, Event, Observer, SecretStore, Secrets, watch,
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

#[test]
fn debug_output_hides_the_stripe_secret_key() {
    let secrets = Secrets {
        stripe_secret_key: "sk_test_123".to_owned(),
    };
    assert!(!format!("{secrets:?}").contains("sk_test_123"));
}

#[tokio::test]
async fn the_traits_can_be_used_as_trait_objects_in_spawned_tasks() {
    let config: Arc<dyn ConfigProvider> =
        Arc::new(StaticConfig(watch::Sender::new(Config::default())));
    let secrets: Arc<dyn SecretStore> = Arc::new(StaticSecrets(watch::Sender::new(Secrets {
        stripe_secret_key: "sk_test_123".to_owned(),
    })));
    let recorder = Recorder::default();
    let observer: Arc<dyn Observer> = Arc::new(recorder.clone());

    tokio::spawn(async move {
        assert_eq!(*config.subscribe().await.borrow(), Config::default());
        let key = secrets.subscribe().await.borrow().stripe_secret_key.clone();
        assert_eq!(key, "sk_test_123");
        observer.observe(Event::Started).await;
    })
    .await
    .unwrap();

    assert_eq!(recorder.events(), [Event::Started]);
}
