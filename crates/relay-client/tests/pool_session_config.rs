//! The session config of the engine side through a real agent and a real Postgres database
//! (sections 8.2, 8.3 and 9 of the relay design).
//!
//! The session config holds no credentials: the agent has the host, the port, the user and
//! the password of Postgres. The application name and the run-time parameters reach
//! Postgres, as the rules of the agent permit and override them.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::pg::*;
use common::*;
use ductkit_observer::{Emitter, Ignore};
use ductkit_relay::RelayServer;
use ductkit_relay_client::LocalRelay;
use ductkit_relay_pool::{ConnectError, PoolConfig, PoolError, RelayExt, SessionConfig};
use ductkit_relay_proto::Token;
use tokio::sync::watch;
use tokio::time::timeout;

/// The user and the password that only the agent has.
const AGENT_USER: &str = "agent_only";
const AGENT_PASSWORD: &str = "the-agent-has-this";

/// The `statement_timeout` that the rules of the agent set.
const RULE_TIMEOUT: &str = "4321ms";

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
    agent.rules.parameters = [("statement_timeout".to_string(), RULE_TIMEOUT.to_string())].into();
    agent.rules.allowed_parameters = ["search_path".to_string()].into();
    let _agent = start_agent(agent, transport);
    let relay = Arc::new(LocalRelay::new(&server, project("p"), token.channel_key()));
    wait_list(&mut server.agents(&project("p")), |list| list.len() == 1).await;

    let config = watch::Sender::new(SessionConfig::new("postgres").unwrap());
    let pool = relay.clone().make_pool(PoolConfig::new(
        config.subscribe(),
        Emitter::new(Arc::new(Ignore)).0,
    ));

    // The session config has no host, port, user or password. The session is the login of
    // the agent, on the server of the agent.
    let session = pool
        .get()
        .await
        .expect("the pool gives a session with no credentials");
    let rows = session
        .query("SELECT name FROM credentials_test ORDER BY id", &[])
        .await
        .expect("the session reads the table");
    let names: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(names, ["one", "two"]);
    let row = session
        .query_one("SELECT current_user::text, session_user::text", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), AGENT_USER);
    assert_eq!(row.get::<_, String>(1), AGENT_USER);
    drop(session);

    // The application name and the parameters reach Postgres through the pool and the agent.
    // The values have a space, a backslash, a tab, a line feed, a carriage return and
    // characters that are not ASCII. The value of
    // the rules wins over the value of the engine.
    let search_path = "\"a b\", \"c\\d\", \"\te\", \"g\nh\rk\", \"\u{e9}\u{a0}f\", public";
    config.send_replace(
        SessionConfig::new("postgres")
            .unwrap()
            .with_application_name("pool session config")
            .unwrap()
            .with_parameter("search_path", search_path)
            .unwrap()
            .with_parameter("statement_timeout", "0")
            .unwrap(),
    );
    let session = pool.get().await.expect("the pool gives a session");
    let row = session
        .query_one(
            "SELECT current_setting('application_name'), current_setting('search_path'), \
             current_setting('statement_timeout')",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "pool session config");
    assert_eq!(row.get::<_, String>(1), search_path);
    assert_eq!(row.get::<_, String>(2), RULE_TIMEOUT);
    drop(session);

    // The agent refuses a parameter that its rules do not permit.
    config.send_replace(
        SessionConfig::new("postgres")
            .unwrap()
            .with_parameter("lock_timeout", "0")
            .unwrap(),
    );
    let error = pool
        .get()
        .await
        .err()
        .expect("the agent refuses the parameter");
    match &error {
        PoolError::Connect(ConnectError::Postgres(error)) => assert_eq!(sqlstate(error), "42501"),
        other => panic!("{other:?}"),
    }

    // The database name matters: the agent refuses a database that is not in its rules.
    config.send_replace(SessionConfig::new("no_such_database").unwrap());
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
async fn a_pool_reads_postgres_through_an_agent_with_the_session_config() {
    let (container, pg) = start_postgres().await;
    let result = tokio::spawn(timeout(Duration::from_secs(120), run(pg))).await;
    container.rm().await.ok();
    match result {
        Ok(Ok(())) => {}
        Ok(Err(_)) => panic!("the test does not finish in 120 seconds"),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
