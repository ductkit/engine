use std::sync::{Arc, Mutex};
use std::time::Duration;

use ductkit_engine::{
    CancellationToken, Config, ConfigProvider, Engine, Event, Observer, SecretStore, Secrets,
    async_trait, watch,
};

struct StaticConfig(watch::Sender<Config>);

#[async_trait]
impl ConfigProvider for StaticConfig {
    async fn subscribe(&self) -> watch::Receiver<Config> {
        self.0.subscribe()
    }
}

struct StaticSecrets(watch::Sender<Secrets>);

#[async_trait]
impl SecretStore for StaticSecrets {
    async fn subscribe(&self) -> watch::Receiver<Secrets> {
        self.0.subscribe()
    }
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Event>>>);

#[async_trait]
impl Observer for Recorder {
    async fn observe(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

fn engine(recorder: Recorder) -> Engine {
    let secrets = Secrets {
        stripe_secret_key: "sk_test_123".to_owned(),
    };
    Engine::new(
        Arc::new(StaticConfig(watch::Sender::new(Config::default()))),
        Arc::new(StaticSecrets(watch::Sender::new(secrets))),
        Arc::new(recorder),
    )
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
    assert_eq!(*recorder.0.lock().unwrap(), [Event::Started]);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("start did not return after cancellation")
        .unwrap();
    assert_eq!(
        *recorder.0.lock().unwrap(),
        [Event::Started, Event::Stopped]
    );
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

    assert_eq!(*recorder.0.lock().unwrap(), [Event::Started]);
}
