//! Agent tests with a real Postgres server in Docker, on Postgres 14 and Postgres 18
//! (section 13 of the design, test item 3).
//!
//! Each test starts one container and runs all cases against it at the same time.
//! Each case has its own time limit. The test names each case that fails.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use common::*;
use ductkit_agent::{AgentConfig, SslMode};
use ductkit_relay_proto::Token;
use ductkit_relay_proto::memory::{self, MemoryListener};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use tokio::io::AsyncReadExt;
use tokio::time::timeout;
use tokio_postgres::NoTls;

/// The time limit of each case.
const CASE_TIME: Duration = Duration::from_secs(90);

/// The init script of the container. It makes the databases and one user for each
/// authentication method, and sets `pg_hba.conf` so that each user gets its method.
const INIT_SCRIPT: &str = r#"#!/bin/bash
set -e
psql -v ON_ERROR_STOP=1 --username postgres <<'SQL'
CREATE DATABASE app;
SET password_encryption = 'scram-sha-256';
CREATE USER scram_user PASSWORD 'scram_pw';
CREATE USER plain_user PASSWORD 'plain_pw';
SET password_encryption = 'md5';
CREATE USER md5_user PASSWORD 'md5_pw';
SQL
cat > "$PGDATA/pg_hba.conf" <<'HBA'
local all all trust
host all scram_user all scram-sha-256
host all md5_user all md5
host all plain_user all password
host all all all scram-sha-256
HBA
"#;

/// The address of the Postgres server of one test.
#[derive(Clone, Copy)]
struct Pg {
    port: u16,
}

/// Starts a Postgres container with SSL on (the snakeoil certificate) and the init script.
async fn start_postgres(version: &str) -> (ContainerAsync<GenericImage>, Pg) {
    let container = GenericImage::new("postgres", version)
        .with_exposed_port(5432.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_copy_to(
            "/docker-entrypoint-initdb.d/init.sh",
            INIT_SCRIPT.as_bytes().to_vec(),
        )
        .with_cmd([
            "postgres",
            "-c",
            "ssl=on",
            "-c",
            "ssl_cert_file=/etc/ssl/certs/ssl-cert-snakeoil.pem",
            "-c",
            "ssl_key_file=/etc/ssl/private/ssl-cert-snakeoil.key",
        ])
        .with_startup_timeout(Duration::from_secs(180))
        .start()
        .await
        .expect("the Postgres container starts");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("the container maps the Postgres port");
    let pg = Pg { port };
    // The entrypoint starts a temporary server for the init script first. Wait for the real server.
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
async fn admin(pg: Pg) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let (client, connection) = tokio_postgres::Config::new()
        .host("127.0.0.1")
        .port(pg.port)
        .user("postgres")
        .password("postgres")
        .dbname("postgres")
        .connect(NoTls)
        .await?;
    tokio::spawn(connection);
    Ok(client)
}

/// Returns an agent config for the server, with one user.
fn agent_config(token: &Token, pg: Pg, user: &str, password: &str) -> AgentConfig {
    let mut config = config(token, "127.0.0.1", pg.port);
    config.postgres.user = user.to_string();
    config.postgres.password = password.to_string();
    config.rules.databases = vec!["app".to_string(), "missing".to_string()];
    config
}

/// Starts an agent with `config` and returns the test relay for its connection.
async fn start(config: AgentConfig) -> (RunningAgent, TestRelay, MemoryListener) {
    let token = config.token.clone();
    let (transport, mut listener) = memory::pair();
    let agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;
    (agent, relay, listener)
}

/// Logs in as `user` through the agent, and checks the session.
async fn login_works(pg: Pg, user: &str, password: &str) {
    let token = Token::generate();
    let (_agent, relay, _listener) = start(agent_config(&token, pg, user, password)).await;
    let client = relay
        .connect_pg(&engine_config("app"))
        .await
        .expect("the login succeeds");
    let row = client
        .query_one("SELECT current_user::text, current_database()::text", &[])
        .await
        .unwrap();
    assert_eq!(
        row.get::<_, String>(0),
        user,
        "the agent logs in as the configured user"
    );
    assert_eq!(row.get::<_, String>(1), "app");
}

async fn scram_sha_256(pg: Pg) {
    login_works(pg, "scram_user", "scram_pw").await;
}

async fn md5(pg: Pg) {
    login_works(pg, "md5_user", "md5_pw").await;
}

async fn cleartext_password(pg: Pg) {
    login_works(pg, "plain_user", "plain_pw").await;
}

async fn a_wrong_password_gives_the_server_error(pg: Pg) {
    for user in ["scram_user", "md5_user", "plain_user"] {
        let token = Token::generate();
        let (_agent, relay, _listener) = start(agent_config(&token, pg, user, "wrong")).await;
        let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
        assert_eq!(sqlstate(&error), "28P01", "{user}");
    }
}

async fn a_session_copies_the_traffic_and_passes_the_engine_parameters(pg: Pg) {
    let token = Token::generate();
    let (_agent, relay, _listener) =
        start(agent_config(&token, pg, "scram_user", "scram_pw")).await;
    let mut engine = engine_config("app");
    engine.application_name("ductkit-agent-test");
    let client = relay.connect_pg(&engine).await.unwrap();
    let row = client
        .query_one("SELECT current_setting('application_name')", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "ductkit-agent-test");

    // A large result crosses many records of the secure channel.
    let row = client
        .query_one("SELECT repeat('x', 3000000)", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0).len(), 3_000_000);

    // A large parameter goes the other way.
    let text = "y".repeat(2_000_000);
    let row = client
        .query_one("SELECT length($1::text)", &[&text])
        .await
        .unwrap();
    assert_eq!(row.get::<_, i32>(0), 2_000_000);
}

/// The parameters of the rules win over the parameters of the engine, also after `RESET ALL`.
/// The agent refuses a parameter that the rules do not permit.
async fn the_rules_override_the_parameters_of_the_engine(pg: Pg) {
    let token = Token::generate();
    let mut config = agent_config(&token, pg, "scram_user", "scram_pw");
    config.rules.parameters = [
        ("statement_timeout".to_string(), "1234ms".to_string()),
        ("maintenance_work_mem".to_string(), "65MB".to_string()),
    ]
    .into();
    config.rules.allowed_parameters = ["search_path".to_string(), "vacuum_mem".to_string()].into();
    let (_agent, relay, _listener) = start(config).await;

    let mut engine = engine_config("app");
    engine.options(
        "-c statement_timeout=0 -c vacuum_mem=1GB -c search_path=\"\u{e9}\\ b\",\\ public",
    );
    let client = relay.connect_pg(&engine).await.expect("the login succeeds");
    let settings = "SELECT current_setting('statement_timeout'), current_setting('search_path'), \
                    current_setting('maintenance_work_mem')";
    for _ in 0..2 {
        let row = client.query_one(settings, &[]).await.unwrap();
        assert_eq!(row.get::<_, String>(0), "1234ms");
        assert_eq!(row.get::<_, String>(1), "\"\u{e9} b\", public");
        // `vacuum_mem` is an old name of `maintenance_work_mem`. The value of the rules
        // comes last, so it wins.
        assert_eq!(row.get::<_, String>(2), "65MB");
        client.batch_execute("RESET ALL").await.unwrap();
    }

    let mut engine = engine_config("app");
    engine.options("-c lock_timeout=0");
    let error = relay.connect_pg(&engine).await.unwrap_err();
    assert_eq!(sqlstate(&error), "42501");
}

async fn an_ssl_request_first_gets_n_and_the_login_continues(pg: Pg) {
    let token = Token::generate();
    let (_agent, relay, _listener) =
        start(agent_config(&token, pg, "scram_user", "scram_pw")).await;
    let mut stream = relay.open_secure().await;
    send(&mut stream, &ssl_request()).await;
    let mut answer = [0u8; 1];
    timeout(STEP, stream.read_exact(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&answer, b"N");
    let mut engine = engine_config("app");
    engine.ssl_mode(tokio_postgres::config::SslMode::Disable);
    let (client, connection) = timeout(STEP, engine.connect_raw(stream, NoTls))
        .await
        .unwrap()
        .expect("the login succeeds");
    tokio::spawn(connection);
    let row = client.query_one("SELECT 1::int4", &[]).await.unwrap();
    assert_eq!(row.get::<_, i32>(0), 1);
}

async fn a_permitted_database_that_does_not_exist_gives_the_server_error(pg: Pg) {
    let token = Token::generate();
    let (_agent, relay, _listener) =
        start(agent_config(&token, pg, "scram_user", "scram_pw")).await;
    let error = relay
        .connect_pg(&engine_config("missing"))
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&error), "3D000");
}

/// Returns true if the session of `client` uses TLS to Postgres.
async fn uses_tls(client: &tokio_postgres::Client) -> bool {
    client
        .query_one(
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

async fn sslmode_disable_prefer_and_require(pg: Pg) {
    for (mode, tls) in [
        (SslMode::Disable, false),
        (SslMode::Prefer, true),
        (SslMode::Require, true),
    ] {
        let token = Token::generate();
        let mut config = agent_config(&token, pg, "scram_user", "scram_pw");
        config.postgres.sslmode = mode;
        let (_agent, relay, _listener) = start(config).await;
        let client = relay.connect_pg(&engine_config("app")).await.unwrap();
        assert_eq!(uses_tls(&client).await, tls, "{mode:?}");
    }
}

async fn sslmode_verify_full_refuses_the_snakeoil_certificate(pg: Pg) {
    let token = Token::generate();
    let mut config = agent_config(&token, pg, "scram_user", "scram_pw");
    config.postgres.sslmode = SslMode::VerifyFull;
    let (_agent, relay, _listener) = start(config).await;
    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "08001");
}

async fn max_sessions_is_shared_by_all_connections(pg: Pg) {
    let token = Token::generate();
    let mut config = agent_config(&token, pg, "scram_user", "scram_pw");
    config.connections = 2;
    config.rules.max_sessions = 1;
    let (_agent, a, mut listener) = start(config).await;
    let b = accept_agent(&mut listener, &token).await;

    let first = a.connect_pg(&engine_config("app")).await.unwrap();
    let error = b.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "53300");
    let error = a.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "53300");

    // When the first session ends, a new session can start.
    drop(first);
    let retry = async {
        loop {
            match b.connect_pg(&engine_config("app")).await {
                Ok(client) => return client,
                Err(error) => assert_eq!(sqlstate(&error), "53300"),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let second = timeout(STEP, retry).await.expect("the session ends");
    second.query_one("SELECT 1::int4", &[]).await.unwrap();
}

/// The limit of 32 counts only streams that are not sessions yet (section 8.4).
/// The server permits 100 connections, and the other cases use fewer than 30.
async fn more_than_32_sessions_can_be_logged_in_at_the_same_time(pg: Pg) {
    const SESSIONS: usize = 34;
    let token = Token::generate();
    let mut config = agent_config(&token, pg, "scram_user", "scram_pw");
    config.rules.max_sessions = SESSIONS;
    let (_agent, relay, _listener) = start(config).await;
    let mut sessions = Vec::new();
    for _ in 0..SESSIONS {
        let client = relay.connect_pg(&engine_config("app")).await.unwrap();
        client.query_one("SELECT 1::int4", &[]).await.unwrap();
        sessions.push(client);
    }
    // One more is above `max_sessions`.
    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "53300");
}

/// A full agent still checks the database and replication first (section 8.3, steps 1 to 3).
async fn a_full_agent_still_refuses_a_bad_database_and_replication_first(pg: Pg) {
    let token = Token::generate();
    let mut config = agent_config(&token, pg, "scram_user", "scram_pw");
    config.rules.max_sessions = 1;
    let (_agent, relay, _listener) = start(config).await;
    let session = relay.connect_pg(&engine_config("app")).await.unwrap();
    for (params, code) in [
        (vec![("user", "u"), ("database", "secret")], "3D000"),
        (
            vec![("user", "u"), ("database", "app"), ("replication", "true")],
            "0A000",
        ),
        (vec![("user", "u"), ("database", "app")], "53300"),
    ] {
        let mut stream = relay.open_secure().await;
        send(&mut stream, &startup_message(&params)).await;
        assert_eq!(read_error_code(&mut stream).await, code);
    }
    session.query_one("SELECT 1::int4", &[]).await.unwrap();
}

async fn a_cancel_ends_a_running_query_with_57014(pg: Pg) {
    let token = Token::generate();
    let (_agent, relay, _listener) =
        start(agent_config(&token, pg, "scram_user", "scram_pw")).await;
    let mut engine = engine_config("app");
    let marker = format!("cancel-{}", token.id());
    engine.application_name(&marker);
    let client = relay.connect_pg(&engine).await.unwrap();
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
    timeout(STEP, running).await.expect("the query starts");

    let stream = relay.open_secure().await;
    timeout(STEP, cancel_token.cancel_query_raw(stream, NoTls))
        .await
        .unwrap()
        .unwrap();
    let result = timeout(Duration::from_secs(10), query)
        .await
        .expect("the cancel ends the query before its 30 seconds")
        .unwrap();
    let error = result.unwrap_err();
    assert_eq!(sqlstate(&error), "57014");
}

async fn a_failed_login_releases_its_session(pg: Pg) {
    let token = Token::generate();
    let mut config = agent_config(&token, pg, "scram_user", "scram_pw");
    config.rules.max_sessions = 1;
    let (_agent, relay, _listener) = start(config).await;
    // The server refuses this database after the authentication.
    let error = relay
        .connect_pg(&engine_config("missing"))
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&error), "3D000");
    let client = relay
        .connect_pg(&engine_config("app"))
        .await
        .expect("the failed login released its session");
    client.query_one("SELECT 1::int4", &[]).await.unwrap();
}

async fn dropping_the_start_future_closes_the_postgres_connection(pg: Pg) {
    let token = Token::generate();
    let (agent, relay, _listener) = start(agent_config(&token, pg, "scram_user", "scram_pw")).await;
    let client = relay.connect_pg(&engine_config("app")).await.unwrap();
    let pid: i32 = client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let admin = admin(pg).await.unwrap();
    let count = "SELECT count(*) FROM pg_stat_activity WHERE pid = $1";
    let live: i64 = admin.query_one(count, &[&pid]).await.unwrap().get(0);
    assert_eq!(live, 1, "the session has a backend");

    drop(agent);
    let gone = async {
        loop {
            let live: i64 = admin.query_one(count, &[&pid]).await.unwrap().get(0);
            if live == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(STEP, gone)
        .await
        .expect("the backend ends after the agent stops");
    // The engine side is still open, so only the agent closed the connection.
    drop(client);
}

/// One case: its name and its code.
type Case = (
    &'static str,
    fn(Pg) -> Pin<Box<dyn Future<Output = ()> + Send>>,
);

/// Runs all cases against one Postgres version at the same time, and names each case that fails.
async fn run_all(version: &str) {
    let (_container, pg) = start_postgres(version).await;
    let cases: Vec<Case> = vec![
        ("scram_sha_256", |pg| Box::pin(scram_sha_256(pg))),
        ("md5", |pg| Box::pin(md5(pg))),
        ("cleartext_password", |pg| Box::pin(cleartext_password(pg))),
        ("a_wrong_password_gives_the_server_error", |pg| {
            Box::pin(a_wrong_password_gives_the_server_error(pg))
        }),
        (
            "a_session_copies_the_traffic_and_passes_the_engine_parameters",
            |pg| Box::pin(a_session_copies_the_traffic_and_passes_the_engine_parameters(pg)),
        ),
        ("the_rules_override_the_parameters_of_the_engine", |pg| {
            Box::pin(the_rules_override_the_parameters_of_the_engine(pg))
        }),
        (
            "an_ssl_request_first_gets_n_and_the_login_continues",
            |pg| Box::pin(an_ssl_request_first_gets_n_and_the_login_continues(pg)),
        ),
        (
            "a_permitted_database_that_does_not_exist_gives_the_server_error",
            |pg| Box::pin(a_permitted_database_that_does_not_exist_gives_the_server_error(pg)),
        ),
        ("sslmode_disable_prefer_and_require", |pg| {
            Box::pin(sslmode_disable_prefer_and_require(pg))
        }),
        (
            "sslmode_verify_full_refuses_the_snakeoil_certificate",
            |pg| Box::pin(sslmode_verify_full_refuses_the_snakeoil_certificate(pg)),
        ),
        ("max_sessions_is_shared_by_all_connections", |pg| {
            Box::pin(max_sessions_is_shared_by_all_connections(pg))
        }),
        ("a_failed_login_releases_its_session", |pg| {
            Box::pin(a_failed_login_releases_its_session(pg))
        }),
        (
            "dropping_the_start_future_closes_the_postgres_connection",
            |pg| Box::pin(dropping_the_start_future_closes_the_postgres_connection(pg)),
        ),
        ("a_cancel_ends_a_running_query_with_57014", |pg| {
            Box::pin(a_cancel_ends_a_running_query_with_57014(pg))
        }),
        (
            "more_than_32_sessions_can_be_logged_in_at_the_same_time",
            |pg| Box::pin(more_than_32_sessions_can_be_logged_in_at_the_same_time(pg)),
        ),
        (
            "a_full_agent_still_refuses_a_bad_database_and_replication_first",
            |pg| Box::pin(a_full_agent_still_refuses_a_bad_database_and_replication_first(pg)),
        ),
    ];
    let handles: Vec<_> = cases
        .into_iter()
        .map(|(name, case)| (name, tokio::spawn(timeout(CASE_TIME, case(pg)))))
        .collect();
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
    assert!(
        failures.is_empty(),
        "Postgres {version}: {} cases fail:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_14() {
    run_all("14").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_18() {
    run_all("18").await;
}
