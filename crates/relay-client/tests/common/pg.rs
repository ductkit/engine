//! A Postgres server in Docker, and real agents for it.

use std::time::Duration;

use ductkit_agent::{Agent, AgentConfig, PostgresConfig, Rules, SslMode};
use ductkit_relay_pool::SessionConfig;
use ductkit_relay_proto::{Token, Transport};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_postgres::NoTls;

/// The password of the user `postgres` in the container.
const PASSWORD: &str = "postgres";

/// The address of the Postgres server of one test file.
#[derive(Clone, Copy, Debug)]
pub struct Pg {
    pub port: u16,
}

/// Starts a `postgres:18` container. Dropping the container removes it.
pub async fn start_postgres() -> (ContainerAsync<GenericImage>, Pg) {
    start_postgres_version("18").await
}

/// Starts a `postgres` container of one version, for example "14". Dropping the container
/// removes it.
pub async fn start_postgres_version(version: &str) -> (ContainerAsync<GenericImage>, Pg) {
    let container = GenericImage::new("postgres", version)
        .with_exposed_port(5432.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", PASSWORD)
        .with_startup_timeout(Duration::from_secs(180))
        .start()
        .await
        .expect("the Postgres container starts");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("the container maps the Postgres port");
    let pg = Pg { port };
    // The entrypoint starts a temporary server first. Wait for the real server.
    let ready = async {
        loop {
            if admin(pg).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    timeout(Duration::from_secs(120), ready)
        .await
        .expect("the Postgres server accepts connections");
    (container, pg)
}

/// Connects to the server directly as the superuser.
pub async fn admin(pg: Pg) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let (client, connection) = tokio_postgres::Config::new()
        .host("127.0.0.1")
        .port(pg.port)
        .user("postgres")
        .password(PASSWORD)
        .dbname("postgres")
        .connect(NoTls)
        .await?;
    tokio::spawn(connection);
    Ok(client)
}

/// Returns an agent config for the server: the user `postgres` and the database `postgres`.
pub fn agent_config(token: &Token, pg: Pg, max_sessions: usize) -> AgentConfig {
    AgentConfig {
        token: token.clone(),
        connections: 1,
        postgres: PostgresConfig {
            host: "127.0.0.1".to_string(),
            port: pg.port,
            user: "postgres".to_string(),
            password: PASSWORD.to_string(),
            sslmode: SslMode::Disable,
            sslrootcert: None,
        },
        rules: Rules {
            databases: vec!["postgres".to_string()],
            max_sessions,
            ..Default::default()
        },
    }
}

/// A running real agent. Dropping it stops the agent.
pub struct RunningAgent(JoinHandle<()>);

impl Drop for RunningAgent {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts a real agent on a transport.
pub fn start_agent<T: Transport>(config: AgentConfig, transport: T) -> RunningAgent {
    RunningAgent(tokio::spawn(async move {
        Agent::new(config, transport).start().await;
    }))
}

/// The engine-side session config: the database `postgres` and an application name.
pub fn engine_config(application_name: &str) -> SessionConfig {
    engine_config_for("postgres", application_name)
}

/// The engine-side session config for a database, with an application name.
pub fn engine_config_for(database: &str, application_name: &str) -> SessionConfig {
    SessionConfig::new(database)
        .unwrap()
        .with_application_name(application_name)
        .unwrap()
}

/// Returns the SQLSTATE of a Postgres error, or a description of the error.
pub fn sqlstate(error: &tokio_postgres::Error) -> String {
    match error.code() {
        Some(code) => code.code().to_string(),
        None => format!("no SQLSTATE: {error}"),
    }
}
