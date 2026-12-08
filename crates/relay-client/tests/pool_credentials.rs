//! The Postgres config of the engine side does not hold the credentials: the agent has the
//! host, the port, the user and the password of Postgres (section 8.3 of the relay design).
//!
//! A pool with nonsense values for these settings gets a session through a real agent, and
//! reads a real Postgres database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::pg::*;
use common::*;
use ductkit_engine::{
    ConnectError, Event, Observer, PoolConfig, PoolError, RelayExt, async_trait, watch,
};
use ductkit_relay::RelayServer;
use ductkit_relay_client::LocalRelay;
use ductkit_relay_proto::Token;
use tokio::time::timeout;

/// An observer that ignores each event.
struct Ignore;

#[async_trait]
impl Observer for Ignore {
    async fn observe(&self, _event: Event) {}
}

/// The user and the password that only the agent has.
const AGENT_USER: &str = "agent_only";
const AGENT_PASSWORD: &str = "the-agent-has-this";

async fn run(pg: Pg) {
    // A role for the agent, and a table that this role can read.
    let direct = admin(pg).await.unwrap();
    direct
        .batch_execute(&format!(
            "CREATE ROLE {AGENT_USER} LOGIN PASSWORD '{AGENT_PASSWORD}';
             CREATE TABLE credentials_test (id int4 PRIMARY KEY, name text NOT NULL);
             INSERT INTO credentials_test VALUES (1, 'one'), (2, 'two');
             GRANT SELECT ON credentials_test TO {AGENT_USER};"
        ))
        .await
        .unwrap();

    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let (transport, _serving) = serve(&server);
    let mut agent = agent_config(&token, pg, 10);
    agent.postgres.user = AGENT_USER.to_string();
    agent.postgres.password = AGENT_PASSWORD.to_string();
    let _agent = start_agent(agent, transport);
    let relay = Arc::new(LocalRelay::new(&server, project("p"), token.channel_key()));
    wait_list(&mut server.agents(&project("p")), |list| list.len() == 1).await;

    // Nonsense for each setting that the agent has: a host that does not exist, a port
    // with no server, a user that Postgres does not have, and a wrong password. Only the
    // database name is real.
    let mut nonsense = tokio_postgres::Config::new();
    nonsense
        .host("no-such-host.invalid")
        .port(1)
        .user("no_such_user")
        .password("a-wrong-password")
        .dbname("postgres");
    // A direct connection with the user and the password of this config fails. So the
    // session below does not get its login from them.
    let mut direct_login = nonsense.clone();
    direct_login.host("127.0.0.1").port(pg.port);
    let error = direct_login
        .connect(tokio_postgres::NoTls)
        .await
        .err()
        .expect("Postgres refuses the nonsense user");
    assert_eq!(sqlstate(&error), "28P01");

    let config = watch::Sender::new(nonsense.clone());
    let pool = relay
        .clone()
        .make_pool(PoolConfig::new(config.subscribe(), Arc::new(Ignore)));
    let session = pool
        .get()
        .await
        .expect("the pool gives a session with nonsense credentials");
    let rows = session
        .query("SELECT name FROM credentials_test ORDER BY id", &[])
        .await
        .expect("the session reads the table");
    let names: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(names, ["one", "two"]);
    // The session is the login of the agent, on the server of the agent.
    let row = session
        .query_one("SELECT current_user::text, session_user::text", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), AGENT_USER);
    assert_eq!(row.get::<_, String>(1), AGENT_USER);
    drop(session);

    // A config with no host, port, user or password works also.
    let mut bare = tokio_postgres::Config::new();
    bare.dbname("postgres");
    config.send_replace(bare);
    let session = pool
        .get()
        .await
        .expect("the pool gives a session with no credentials");
    let row = session
        .query_one("SELECT current_user::text", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), AGENT_USER);
    drop(session);

    // The database name is the setting that matters: the agent refuses a database that
    // is not in its rules.
    let mut other_database = nonsense;
    other_database.dbname("no_such_database");
    config.send_replace(other_database);
    let error = pool
        .get()
        .await
        .err()
        .expect("the agent refuses the database");
    match &error {
        PoolError::Connect(ConnectError::Postgres(error)) => assert_eq!(sqlstate(error), "3D000"),
        other => panic!("{other:?}"),
    }
    pool.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pool_with_nonsense_credentials_reads_postgres_through_an_agent() {
    let (container, pg) = start_postgres().await;
    let result = tokio::spawn(timeout(Duration::from_secs(120), run(pg))).await;
    container.rm().await.ok();
    match result {
        Ok(Ok(())) => {}
        Ok(Err(_)) => panic!("the test does not finish in 120 seconds"),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
