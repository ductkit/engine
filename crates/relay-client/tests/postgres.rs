//! `RelayExt::connect` and `RelayExt::cancel` with real agents and a real Postgres server in
//! Docker, through `LocalRelay` and through `RelayClient` (section 13, test item 4).
//!
//! The test starts one container and runs all cases against it at the same time. Each case
//! has its own time limit. The test names each case that fails.

mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use common::pg::*;
use common::*;
use ductkit_engine::{AgentId, ConnectError, Relay, RelayExt, RelaySession};
use ductkit_relay::RelayServer;
use ductkit_relay_client::{LocalRelay, RelayClient};
use ductkit_relay_proto::Token;
use ductkit_relay_proto::memory::MemoryTransport;
use tokio::time::timeout;

/// The time limit of each case.
const CASE_TIME: Duration = Duration::from_secs(120);

/// The `Relay` implementation of a case.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Local,
    Client,
}

/// A relay with one project, and the `Relay` of the engine for it.
struct World {
    pg: Pg,
    token: Token,
    transport: MemoryTransport,
    relay: Arc<dyn Relay>,
    _serving: Serving,
}

impl World {
    fn new(pg: Pg, kind: Kind) -> World {
        let token = Token::generate();
        let server = RelayServer::new(Tokens::with("p", &token));
        let (transport, serving) = serve(&server);
        let relay: Arc<dyn Relay> = match kind {
            Kind::Local => Arc::new(LocalRelay::new(&server, project("p"), token.channel_key())),
            Kind::Client => Arc::new(RelayClient::new(
                transport.clone(),
                token.id().to_string(),
                token.engine_auth_key(),
                token.channel_key(),
            )),
        };
        World {
            pg,
            token,
            transport,
            relay,
            _serving: serving,
        }
    }

    /// Starts a real agent, and waits until the relay lists it. Returns the agent and its ID.
    async fn agent(&self, max_sessions: usize) -> (RunningAgent, AgentId) {
        let mut list = self.relay.agents().await;
        let before = list.borrow_and_update().clone();
        let config = agent_config(&self.token, self.pg, max_sessions);
        let agent = start_agent(config, self.transport.clone());
        wait_list(&mut list, |list| list.len() == before.len() + 1).await;
        let id = list
            .borrow()
            .iter()
            .find(|id| !before.contains(id))
            .cloned()
            .expect("a new agent is in the list");
        (agent, id)
    }

    /// Connects through the relay, spawns the connection, and checks the session.
    async fn session(&self, application_name: &str) -> (tokio_postgres::Client, AgentId) {
        let session = timeout(
            Duration::from_secs(30),
            self.relay.connect(&engine_config(application_name)),
        )
        .await
        .expect("connect finishes in time")
        .expect("connect gives a session");
        let RelaySession {
            client,
            connection,
            agent,
            ..
        } = session;
        tokio::spawn(connection);
        let row = client
            .query_one("SELECT current_user::text, 1::int4", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<_, String>(0), "postgres");
        assert_eq!(row.get::<_, i32>(1), 1);
        (client, agent)
    }
}

async fn a_session_works(pg: Pg, kind: Kind) {
    let world = World::new(pg, kind);
    let (_a, a) = world.agent(10).await;
    let (_b, b) = world.agent(10).await;
    let (client, agent) = world.session("session-works").await;
    assert!(agent == a || agent == b);
    client
        .batch_execute("CREATE TEMP TABLE t (n int4); INSERT INTO t VALUES (7)")
        .await
        .unwrap();
    let row = client.query_one("SELECT n FROM t", &[]).await.unwrap();
    assert_eq!(row.get::<_, i32>(0), 7);
}

async fn a_cancel_reaches_the_agent_of_the_session(pg: Pg, kind: Kind) {
    let world = World::new(pg, kind);
    let (_a, _) = world.agent(10).await;
    let (_b, _) = world.agent(10).await;
    let marker = format!("cancel-{}-{kind:?}", world.token.id());
    let (client, agent) = world.session(&marker).await;
    let cancel_token = client.cancel_token();
    let query = tokio::spawn(async move { client.query("SELECT pg_sleep(30)", &[]).await });

    // Wait until the query runs on the server.
    let admin = admin(pg).await.unwrap();
    let running = async {
        loop {
            let row = admin
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE application_name = $1 AND state = 'active'",
                    &[&marker],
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

    world
        .relay
        .cancel(&agent, cancel_token)
        .await
        .expect("the cancel succeeds");
    let result = timeout(Duration::from_secs(10), query)
        .await
        .expect("the cancel ends the query before its 30 seconds")
        .unwrap();
    assert_eq!(sqlstate(&result.unwrap_err()), "57014");
}

async fn connect_uses_the_other_agent_when_one_stops(pg: Pg, kind: Kind) {
    let world = World::new(pg, kind);
    let (a_agent, a) = world.agent(10).await;
    let (_b, b) = world.agent(10).await;
    drop(a_agent);
    // Connect at once: the list can still have the stopped agent.
    let mut sessions = Vec::new();
    for _ in 0..6 {
        let (client, agent) = world.session("agent-stops").await;
        assert_eq!(agent, b, "the session is on the agent that runs");
        assert_ne!(agent, a);
        sessions.push(client);
    }
}

async fn connect_uses_the_other_agent_when_one_is_full(pg: Pg, kind: Kind) {
    let world = World::new(pg, kind);
    let (_a, a) = world.agent(1).await;
    // The only agent gets the first session, and is then full.
    let (_first, agent) = world.session("agent-full").await;
    assert_eq!(agent, a);
    let (_b, b) = world.agent(10).await;
    let mut sessions = Vec::new();
    for _ in 0..6 {
        let (client, agent) = world.session("agent-full").await;
        assert_eq!(agent, b, "the session is on the agent with room");
        sessions.push(client);
    }
}

async fn all_agents_full_gives_53300(pg: Pg, kind: Kind) {
    let world = World::new(pg, kind);
    let (_a, _) = world.agent(1).await;
    let (_b, _) = world.agent(1).await;
    let _first = world.session("all-full").await;
    let _second = world.session("all-full").await;
    let result = timeout(
        Duration::from_secs(30),
        world.relay.connect(&engine_config("all-full")),
    )
    .await
    .expect("connect finishes in time");
    match result {
        Err(ConnectError::Postgres(error)) => assert_eq!(sqlstate(&error), "53300"),
        Err(other) => panic!("expected 53300, got {other}"),
        Ok(_) => panic!("expected 53300, got a session"),
    }
}

/// One case: its name and its code.
type Case = (
    &'static str,
    fn(Pg, Kind) -> Pin<Box<dyn Future<Output = ()> + Send>>,
);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_ext_with_real_agents_and_postgres() {
    let (container, pg) = start_postgres().await;
    let cases: Vec<Case> = vec![
        ("a_session_works", |pg, kind| {
            Box::pin(a_session_works(pg, kind))
        }),
        ("a_cancel_reaches_the_agent_of_the_session", |pg, kind| {
            Box::pin(a_cancel_reaches_the_agent_of_the_session(pg, kind))
        }),
        ("connect_uses_the_other_agent_when_one_stops", |pg, kind| {
            Box::pin(connect_uses_the_other_agent_when_one_stops(pg, kind))
        }),
        (
            "connect_uses_the_other_agent_when_one_is_full",
            |pg, kind| Box::pin(connect_uses_the_other_agent_when_one_is_full(pg, kind)),
        ),
        ("all_agents_full_gives_53300", |pg, kind| {
            Box::pin(all_agents_full_gives_53300(pg, kind))
        }),
    ];
    let mut handles = Vec::new();
    for kind in [Kind::Local, Kind::Client] {
        for (name, case) in &cases {
            let handle = tokio::spawn(timeout(CASE_TIME, case(pg, kind)));
            handles.push((format!("{name} ({kind:?})"), handle));
        }
    }
    let mut failures = Vec::new();
    for (name, handle) in handles {
        match handle.await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => failures.push(format!("{name}: does not finish in {CASE_TIME:?}")),
            Err(error) => {
                let message = match error.try_into_panic() {
                    Ok(panic) => panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_default(),
                    Err(error) => error.to_string(),
                };
                failures.push(format!("{name}: {message}"));
            }
        }
    }
    container.rm().await.ok();
    assert!(
        failures.is_empty(),
        "{} cases fail:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
