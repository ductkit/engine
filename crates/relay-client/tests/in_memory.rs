//! Tests for `LocalRelay::in_memory`: the direct access mode, with a relay server and an
//! agent in the process of the engine (section 6.5).
//!
//! The tests without a Postgres server use a Postgres address with no server (port 1). The
//! agent refuses most of their logins before it connects. A login that the agent permits
//! fails to connect, with `08001`. The test with Postgres needs Docker.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::pg::*;
use common::*;
use ductkit_agent::{PostgresConfig, Rules, SslMode};
use ductkit_engine::{
    ConnectError, Event, Observer, PoolConfig, Relay, RelayExt, RelaySession, async_trait,
};
use ductkit_relay_client::LocalRelay;
use ductkit_relay_proto::Token;
use tokio::sync::watch;
use tokio::time::timeout;

/// The time limit of each case of the test with Postgres.
const CASE_TIME: Duration = Duration::from_secs(120);

/// Returns the settings of an agent that never reaches Postgres: no server listens on port 1.
fn unreachable_postgres(databases: &[&str]) -> (PostgresConfig, Rules) {
    let postgres = PostgresConfig {
        host: "127.0.0.1".into(),
        port: 1,
        user: "local".into(),
        password: String::new(),
        sslmode: SslMode::Disable,
        sslrootcert: None,
    };
    let rules = Rules {
        databases: databases.iter().map(|d| d.to_string()).collect(),
        max_sessions: 1,
    };
    (postgres, rules)
}

/// Returns the settings of an agent for the Postgres server in Docker.
fn real_postgres(pg: Pg) -> (PostgresConfig, Rules) {
    let config = agent_config(&Token::generate(), pg, 10);
    (config.postgres, config.rules)
}

/// Connects to `database` and returns the SQLSTATE of the error, or a description of an
/// error without a SQLSTATE. Panics if the connect gives a session.
async fn connect_error(relay: &LocalRelay, database: &str) -> String {
    let mut config = engine_config("in-memory");
    config.dbname(database);
    match timeout(WAIT, relay.connect(&config)).await.unwrap() {
        Ok(_) => panic!("expected an error for the database {database:?}, got a session"),
        Err(ConnectError::Postgres(error)) => sqlstate(&error),
        Err(other) => format!("not a Postgres error: {other}"),
    }
}

/// Waits until the list holds one agent, and that agent is not `old`. Returns it.
async fn wait_for_new_agent(
    relay: &LocalRelay,
    old: &ductkit_engine::AgentId,
) -> ductkit_engine::AgentId {
    let mut agents = relay.agents().await;
    timeout(
        WAIT,
        agents.wait_for(|ids| ids.len() == 1 && &ids[0] != old),
    )
    .await
    .expect("a new agent registers")
    .expect("the relay keeps the list")[0]
        .clone()
}

/// An observer that ignores each event.
struct Ignore;

#[async_trait]
impl Observer for Ignore {
    async fn observe(&self, _event: Event) {}
}

/// Waits until Postgres has no connection with this application name.
async fn wait_for_no_backends(pg: Pg, application_name: &str) {
    timeout(WAIT, async {
        while backends(pg, application_name).await != 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the Postgres connection closes");
}

/// Opens a session and spawns its connection.
async fn session(relay: &LocalRelay, application_name: &str) -> tokio_postgres::Client {
    let RelaySession {
        client, connection, ..
    } = timeout(WAIT, relay.connect(&engine_config(application_name)))
        .await
        .unwrap()
        .expect("a session through the embedded agent");
    tokio::spawn(connection);
    client
}

/// Returns the number of Postgres connections with this application name.
async fn backends(pg: Pg, application_name: &str) -> i64 {
    let admin = admin(pg).await.expect("the admin connects");
    admin
        .query_one(
            "select count(*) from pg_stat_activity where application_name = $1",
            &[&application_name],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
async fn in_memory_returns_when_the_agent_is_registered() {
    let (_settings, config) = watch::channel(unreachable_postgres(&["a"]));
    let relay = timeout(WAIT, LocalRelay::in_memory(config)).await.unwrap();
    assert_eq!(relay.agents().await.borrow().len(), 1);
}

#[tokio::test]
async fn dropping_the_relay_stops_the_agent_task() {
    let (settings, config) = watch::channel(unreachable_postgres(&["a"]));
    let relay = timeout(WAIT, LocalRelay::in_memory(config)).await.unwrap();
    drop(relay);
    // The agent task holds the only receiver. When the task stops, the receiver goes.
    timeout(WAIT, settings.closed())
        .await
        .expect("the agent task stops");
}

#[tokio::test]
async fn a_change_of_the_rules_applies_to_new_logins() {
    let (settings, config) = watch::channel(unreachable_postgres(&["a"]));
    let relay = timeout(WAIT, LocalRelay::in_memory(config)).await.unwrap();
    let first = relay.agents().await.borrow()[0].clone();
    assert_eq!(connect_error(&relay, "b").await, "3D000");

    settings.send_modify(|(_, rules)| rules.databases = vec!["b".into()]);
    wait_for_new_agent(&relay, &first).await;
    assert_eq!(connect_error(&relay, "a").await, "3D000");
    // The agent now permits "b", so it tries to reach Postgres and cannot.
    assert_eq!(connect_error(&relay, "b").await, "08001");
}

#[tokio::test]
async fn the_agent_keeps_running_after_the_sender_is_dropped() {
    let (settings, config) = watch::channel(unreachable_postgres(&["a"]));
    let relay = timeout(WAIT, LocalRelay::in_memory(config)).await.unwrap();
    let agent = relay.agents().await.borrow()[0].clone();
    drop(settings);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*relay.agents().await.borrow(), std::slice::from_ref(&agent));
    relay.open(&agent).await.unwrap();
    // The agent still has the last settings: it refuses the database "b".
    assert_eq!(connect_error(&relay, "b").await, "3D000");
}

#[tokio::test]
async fn the_agent_keeps_running_after_a_new_value_and_a_dropped_sender() {
    let (settings, config) = watch::channel(unreachable_postgres(&["local"]));
    let relay = timeout(WAIT, LocalRelay::in_memory(config)).await.unwrap();
    let initial = relay.agents().await.borrow()[0].clone();
    settings.send_modify(|(_, rules)| rules.max_sessions = 2);
    drop(settings);
    let agent = wait_for_new_agent(&relay, &initial).await;
    relay.open(&agent).await.unwrap();
}

/// A session reaches Postgres. The engine gives no host, port or password, and its user is
/// ignored: the agent logs in with the settings from the watcher.
async fn a_session_works(pg: Pg) {
    let (_settings, config) = watch::channel(real_postgres(pg));
    let relay = LocalRelay::in_memory(config).await;
    let client = session(&relay, "in-memory-works").await;
    let row = client.query_one("select current_user", &[]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), "postgres");
}

/// A change of the settings closes the open sessions, and the next login uses the new settings.
async fn a_change_closes_the_sessions_and_applies_the_new_settings(pg: Pg) {
    let (settings, config) = watch::channel(real_postgres(pg));
    let relay = LocalRelay::in_memory(config).await;
    let first = relay.agents().await.borrow()[0].clone();
    let client = session(&relay, "in-memory-change").await;
    client.simple_query("select 1").await.unwrap();

    settings.send_modify(|(postgres, _)| postgres.password = "wrong".into());
    wait_for_new_agent(&relay, &first).await;
    timeout(WAIT, async {
        while !client.is_closed() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the session of the old agent closes");
    wait_for_no_backends(pg, "in-memory-change").await;
    assert_eq!(connect_error(&relay, "postgres").await, "28P01");
}

/// A pool on the relay gives a session that works after a change of the credentials, and
/// the session uses the new credentials.
async fn a_pool_follows_a_change_of_the_credentials(pg: Pg) {
    admin(pg)
        .await
        .unwrap()
        .batch_execute("CREATE ROLE in_memory_rotated LOGIN PASSWORD 'rotated'")
        .await
        .unwrap();
    let (settings, config) = watch::channel(real_postgres(pg));
    let relay = Arc::new(LocalRelay::in_memory(config).await);
    let first = relay.agents().await.borrow()[0].clone();
    let mut engine = tokio_postgres::Config::new();
    engine.dbname("postgres");
    let engine = watch::Sender::new(engine);
    let pool = relay
        .clone()
        .make_pool(PoolConfig::new(engine.subscribe(), Arc::new(Ignore)));
    let session = pool.get().await.expect("a session before the change");
    let row = session
        .query_one("SELECT current_user::text", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "postgres");
    drop(session);

    settings.send_modify(|(postgres, _)| {
        postgres.user = "in_memory_rotated".into();
        postgres.password = "rotated".into();
    });
    wait_for_new_agent(&relay, &first).await;
    let session = pool.get().await.expect("a session after the change");
    let row = session
        .query_one("SELECT current_user::text", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "in_memory_rotated");
    drop(session);
    pool.close();
}

/// Dropping the relay stops the agent, so its Postgres connections close.
async fn dropping_the_relay_closes_the_postgres_sessions(pg: Pg) {
    let (_settings, config) = watch::channel(real_postgres(pg));
    let relay = LocalRelay::in_memory(config).await;
    let client = session(&relay, "in-memory-drop").await;
    client.simple_query("select 1").await.unwrap();
    assert_eq!(backends(pg, "in-memory-drop").await, 1);

    drop(relay);
    wait_for_no_backends(pg, "in-memory-drop").await;
    assert!(client.simple_query("select 1").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_memory_with_postgres() {
    let (container, pg) = start_postgres().await;
    timeout(CASE_TIME, a_session_works(pg))
        .await
        .expect("a_session_works finishes");
    timeout(
        CASE_TIME,
        a_change_closes_the_sessions_and_applies_the_new_settings(pg),
    )
    .await
    .expect("a_change_closes_the_sessions_and_applies_the_new_settings finishes");
    timeout(CASE_TIME, a_pool_follows_a_change_of_the_credentials(pg))
        .await
        .expect("a_pool_follows_a_change_of_the_credentials finishes");
    timeout(
        CASE_TIME,
        dropping_the_relay_closes_the_postgres_sessions(pg),
    )
    .await
    .expect("dropping_the_relay_closes_the_postgres_sessions finishes");
    container.rm().await.ok();
}
