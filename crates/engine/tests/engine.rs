mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Behaviour, FakeRelay, key};
use ductkit_engine::{
    CancellationToken, Config, ConfigProvider, ConnectError, Engine, Event, Observer, Relay,
    SecretStore, Secrets, async_trait, watch,
};
use tokio_postgres::SimpleQueryMessage;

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

/// Records each event. Tests can wait for a number of events.
#[derive(Clone)]
struct Recorder(Arc<Mutex<Vec<Event>>>, Arc<watch::Sender<usize>>);

impl Default for Recorder {
    fn default() -> Self {
        Recorder(Arc::default(), Arc::new(watch::Sender::new(0)))
    }
}

impl Recorder {
    fn events(&self) -> Vec<Event> {
        self.0.lock().unwrap().clone()
    }

    async fn wait_for(&self, count: usize) {
        let mut receiver = self.1.subscribe();
        tokio::time::timeout(Duration::from_secs(30), receiver.wait_for(|n| *n >= count))
            .await
            .expect("the events did not arrive in time")
            .unwrap();
    }
}

#[async_trait]
impl Observer for Recorder {
    async fn observe(&self, event: Event) {
        self.0.lock().unwrap().push(event);
        self.1.send_modify(|n| *n += 1);
    }
}

fn engine_with_relay(recorder: Recorder, relay: Arc<dyn Relay>) -> Engine {
    let secrets = Secrets {
        stripe_secret_key: "sk_test_123".to_owned(),
    };
    Engine::new(
        Arc::new(StaticConfig(watch::Sender::new(Config::default()))),
        Arc::new(StaticSecrets(watch::Sender::new(secrets))),
        Arc::new(recorder),
        relay,
    )
}

fn engine(recorder: Recorder) -> Engine {
    engine_with_relay(recorder, FakeRelay::new(key(1)))
}

fn pg_config() -> tokio_postgres::Config {
    let mut config = tokio_postgres::Config::new();
    config.dbname("app");
    config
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

#[tokio::test]
async fn connect_database_reports_the_opened_and_the_closed_session() {
    let relay = FakeRelay::new(key(1));
    let (agent, log) = relay.add_agent(
        key(1),
        Behaviour::Serve {
            process_id: 1,
            secret_key: 2,
        },
    );
    let recorder = Recorder::default();
    let engine = engine_with_relay(recorder.clone(), relay);

    let start = tokio::time::Instant::now();
    let (client, served_by) = tokio::time::timeout(
        Duration::from_secs(30),
        engine.connect_database(&pg_config()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(served_by, agent);
    assert_eq!(
        recorder.events(),
        [Event::RelaySessionOpened {
            agent: agent.clone()
        }]
    );

    let rows = client.simple_query("SELECT 1").await.unwrap();
    assert!(
        rows.iter().any(
            |message| matches!(message, SimpleQueryMessage::Row(row) if row.get(0) == Some("1"))
        )
    );
    drop(client);
    recorder.wait_for(2).await;
    let elapsed = start.elapsed();

    let agent_stats = log.stats.lock().unwrap()[0].clone();
    match &recorder.events()[1] {
        Event::RelaySessionClosed {
            agent: closed_agent,
            bytes_sent,
            bytes_received,
            duration,
        } => {
            assert_eq!(*closed_agent, agent);
            assert!(*bytes_sent > 0);
            assert!(*bytes_received > 0);
            assert_eq!(*bytes_sent, agent_stats.bytes_received());
            assert_eq!(*bytes_received, agent_stats.bytes_sent());
            assert!(*duration <= elapsed, "{duration:?} > {elapsed:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn connect_database_reports_a_failed_connect() {
    let recorder = Recorder::default();
    let engine = engine_with_relay(recorder.clone(), FakeRelay::new(key(1)));

    let error = engine.connect_database(&pg_config()).await.unwrap_err();
    assert!(matches!(error, ConnectError::NoAgents), "{error:?}");
    assert_eq!(
        recorder.events(),
        [Event::RelayConnectFailed {
            error: ConnectError::NoAgents.to_string()
        }]
    );
}
