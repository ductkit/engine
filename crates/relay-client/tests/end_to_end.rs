//! The end-to-end test (section 13, test item 7): the engine, the local relay, two real
//! agents and Postgres in one process, with the in-memory transport.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::pg::*;
use common::*;
use ductkit_engine::{
    Config, ConfigProvider, Engine, Event, Observer, SecretStore, Secrets, async_trait, watch,
};
use ductkit_relay::RelayServer;
use ductkit_relay_client::LocalRelay;
use ductkit_relay_proto::Token;
use tokio::time::timeout;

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

/// Records each event. A test can wait for a number of events.
#[derive(Clone)]
struct Recorder(Arc<Mutex<Vec<Event>>>, Arc<watch::Sender<usize>>);

impl Recorder {
    fn new() -> Self {
        Recorder(Arc::default(), Arc::new(watch::Sender::new(0)))
    }

    fn events(&self) -> Vec<Event> {
        self.0.lock().unwrap().clone()
    }

    async fn wait_for(&self, count: usize) {
        let mut receiver = self.1.subscribe();
        timeout(Duration::from_secs(30), receiver.wait_for(|n| *n >= count))
            .await
            .expect("the events arrive in time")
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

async fn run(pg: Pg) {
    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let (transport, _serving) = serve(&server);
    let _a = start_agent(agent_config(&token, pg, 10), transport.clone());
    let _b = start_agent(agent_config(&token, pg, 10), transport.clone());
    let relay = Arc::new(LocalRelay::new(&server, project("p"), token.channel_key()));
    wait_list(&mut server.agents(&project("p")), |list| list.len() == 2).await;
    let agents = server.agents(&project("p")).borrow().clone();

    let recorder = Recorder::new();
    let secrets = Secrets {
        stripe_secret_key: "sk_test_123".to_owned(),
    };
    let engine = Engine::new(
        Arc::new(StaticConfig(watch::Sender::new(Config::default()))),
        Arc::new(StaticSecrets(watch::Sender::new(secrets))),
        Arc::new(recorder.clone()),
        relay,
    );

    let (client, agent) = engine
        .connect_database(&engine_config("end-to-end"))
        .await
        .expect("the engine connects to Postgres through the relay");
    assert!(agents.contains(&agent));
    client
        .batch_execute(
            "CREATE TABLE end_to_end (id int4 PRIMARY KEY, name text NOT NULL);
             INSERT INTO end_to_end VALUES (1, 'one'), (2, 'two');",
        )
        .await
        .unwrap();
    let rows = client
        .query("SELECT id, name FROM end_to_end ORDER BY id", &[])
        .await
        .unwrap();
    let rows: Vec<(i32, String)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    assert_eq!(rows, vec![(1, "one".to_string()), (2, "two".to_string())]);

    recorder.wait_for(1).await;
    assert_eq!(
        recorder.events(),
        vec![Event::RelaySessionOpened {
            agent: agent.clone()
        }]
    );

    // Dropping the client ends the connection of the session.
    drop(client);
    recorder.wait_for(2).await;
    let events = recorder.events();
    assert_eq!(events.len(), 2, "{events:?}");
    match &events[1] {
        Event::RelaySessionClosed {
            agent: closed,
            bytes_sent,
            bytes_received,
            ..
        } => {
            assert_eq!(*closed, agent);
            assert!(*bytes_sent > 0, "bytes sent: {bytes_sent}");
            assert!(*bytes_received > 0, "bytes received: {bytes_received}");
        }
        other => panic!("expected RelaySessionClosed, got {other:?}"),
    }

    // The table is in the database: a direct connection reads it.
    let admin = admin(pg).await.unwrap();
    let count: i64 = admin
        .query_one("SELECT count(*) FROM end_to_end", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_uses_postgres_through_the_local_relay_and_two_agents() {
    let (container, pg) = start_postgres().await;
    let result = tokio::spawn(timeout(Duration::from_secs(120), run(pg))).await;
    container.rm().await.ok();
    match result {
        Ok(Ok(())) => {}
        Ok(Err(_)) => panic!("the test does not finish in 120 seconds"),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
