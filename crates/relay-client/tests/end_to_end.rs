//! The end-to-end test (section 13, test item 7): the engine, the local relay, two real
//! agents and Postgres in one process, with the in-memory transport.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::pg::*;
use common::*;
use ductkit_engine::{
    Bytes, Config, ConfigProvider, Engine, Event, Observer, PoolConfig, RelayExt, StripeApi,
    StripeRequest, StripeResponse, StripeTransportError, async_trait, http, watch,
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

/// A `StripeApi` that answers each request with an empty object.
struct NoStripe;

#[async_trait]
impl StripeApi for NoStripe {
    async fn send(&self, _request: StripeRequest) -> Result<StripeResponse, StripeTransportError> {
        Ok(StripeResponse {
            status: http::StatusCode::OK,
            headers: http::HeaderMap::new(),
            body: Bytes::from_static(b"{}"),
        })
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
    let _engine = Engine::new(
        Arc::new(StaticConfig(watch::Sender::new(Config::default()))),
        Arc::new(recorder.clone()),
        relay.clone(),
        Arc::new(NoStripe),
    );

    // The pool has one session, so each `get` gives the same session.
    let pg_config = watch::Sender::new(engine_config("end-to-end"));
    let mut pool_config = PoolConfig::new(pg_config.subscribe(), Arc::new(recorder.clone()));
    pool_config.max_size = 1;
    let pool = relay.clone().make_pool(pool_config);
    let client = pool
        .get()
        .await
        .expect("the engine connects to Postgres through the relay");
    let agent = client.agent().clone();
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

    // The session goes back to the pool. The pool resets it, so the temporary table and
    // the setting of this consumer are gone for the next consumer of the same session.
    client
        .batch_execute(
            "CREATE TEMPORARY TABLE scratch (id int4);
             SET statement_timeout = '7s';
             CREATE TYPE mood AS ENUM ('ok');
             CREATE TYPE shade AS ENUM ('dark');",
        )
        .await
        .unwrap();
    // This query makes the client prepare the statements of its type cache.
    let rows = client.query("SELECT 'ok'::mood", &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    drop(client);
    let client = pool.get().await.expect("the pool gives the session again");
    assert_eq!(*client.agent(), agent);
    let error = client
        .batch_execute("SELECT * FROM scratch")
        .await
        .expect_err("the temporary table is gone");
    assert_eq!(sqlstate(&error), "42P01");
    let timeout_setting: String = client
        .query_one("SHOW statement_timeout", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(timeout_setting, "0");
    // The reset keeps the prepared statements, so the type cache of the client works.
    let rows = client
        .query("SELECT 'dark'::shade", &[])
        .await
        .expect("the client reads a new type after the reset");
    assert_eq!(rows.len(), 1);
    assert_eq!(recorder.events().len(), 1, "the pool opened one session");

    // A cancel stops a query that runs on a pooled session. The cancel goes to the agent
    // of the session.
    let cancel_token = client.cancel_token();
    let query = tokio::spawn(async move {
        let result = client.query("SELECT pg_sleep(30)", &[]).await;
        (client, result)
    });
    let direct = admin(pg).await.unwrap();
    let running = async {
        loop {
            let row = direct
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE application_name = 'end-to-end' AND state = 'active'",
                    &[],
                )
                .await
                .unwrap();
            if row.get::<_, i64>(0) == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(Duration::from_secs(20), running)
        .await
        .expect("the query starts");
    relay
        .cancel(&agent, cancel_token)
        .await
        .expect("the cancel succeeds");
    let (client, result) = timeout(Duration::from_secs(10), query)
        .await
        .expect("the cancel stops the query")
        .unwrap();
    assert_eq!(
        sqlstate(&result.expect_err("the query is cancelled")),
        "57014"
    );
    // The session still works after the cancel, and the pool gives it again.
    let one: i32 = client.query_one("SELECT 1", &[]).await.unwrap().get(0);
    assert_eq!(one, 1);
    drop(client);
    let client = pool.get().await.expect("the pool gives the session again");
    assert_eq!(*client.agent(), agent);
    assert_eq!(recorder.events().len(), 1, "the pool opened one session");

    // The reset removes a statement that a consumer made with the SQL command `PREPARE`.
    client
        .batch_execute("PREPARE answer AS SELECT 42")
        .await
        .unwrap();
    drop(client);
    let client = pool.get().await.expect("the pool gives the session again");
    client
        .batch_execute("PREPARE answer AS SELECT 43")
        .await
        .expect("the statement of the last consumer is gone");
    assert_eq!(recorder.events().len(), 1, "the pool opened one session");

    // A consumer leaves a transaction open. The pool closes that session, and Postgres
    // rolls the transaction back. The next consumer gets a new session.
    client
        .batch_execute("BEGIN; INSERT INTO end_to_end VALUES (3, 'three');")
        .await
        .unwrap();
    drop(client);
    recorder.wait_for(2).await;
    match &recorder.events()[1] {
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
    let client = pool.get().await.expect("the pool opens a new session");
    let count: i64 = client
        .query_one("SELECT count(*) FROM end_to_end", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 2);
    let second_agent = client.agent().clone();
    assert_eq!(
        recorder.events()[2],
        Event::RelaySessionOpened {
            agent: second_agent.clone()
        }
    );

    // The close of the pool and the drop of the session end the connection.
    pool.close();
    drop(client);
    recorder.wait_for(4).await;
    let events = recorder.events();
    assert_eq!(events.len(), 4, "{events:?}");
    assert!(
        matches!(&events[3], Event::RelaySessionClosed { agent, .. } if *agent == second_agent),
        "{events:?}"
    );

    // The table is in the database: a direct connection reads it.
    let admin = admin(pg).await.unwrap();
    let count: i64 = admin
        .query_one("SELECT count(*) FROM end_to_end", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 2);
}

async fn run_on_version(version: &str) {
    let (container, pg) = start_postgres_version(version).await;
    let result = tokio::spawn(timeout(Duration::from_secs(120), run(pg))).await;
    container.rm().await.ok();
    match result {
        Ok(Ok(())) => {}
        Ok(Err(_)) => panic!("the test does not finish in 120 seconds"),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_uses_postgres_14_through_the_local_relay_and_two_agents() {
    run_on_version("14").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_uses_postgres_18_through_the_local_relay_and_two_agents() {
    run_on_version("18").await;
}
