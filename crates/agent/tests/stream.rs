//! Tests for the handling of a stream that need no real Postgres server:
//! the first message, the refusals before the login, the limits, and `sslmode`
//! against a fake server.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use ductkit_agent::SslMode;
use ductkit_relay_proto::memory;
use ductkit_relay_proto::{SecureStream, Token};
use tokio::time::timeout;

#[tokio::test(start_paused = true)]
async fn a_bad_first_message_gets_08p01_and_the_stream_closes() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    // A message with an unknown request code.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &[0, 0, 0, 8, 0, 0, 0, 1]).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
    timeout(STEP, wait_closed(&mut stream)).await.unwrap();

    // A `StartupMessage` with protocol 3.2.
    let mut stream = relay.open_secure().await;
    let mut message = startup_message(&[("user", "u"), ("database", "app")]);
    message[4..8].copy_from_slice(&196610u32.to_be_bytes());
    send(&mut stream, &message).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
    timeout(STEP, wait_closed(&mut stream)).await.unwrap();

    // A length that is too small.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &[0, 0, 0, 2]).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
    timeout(STEP, wait_closed(&mut stream)).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_ssl_or_gssenc_request_gets_n_and_the_agent_reads_the_next_message() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    for requests in [
        vec![ssl_request()],
        vec![gssenc_request()],
        vec![gssenc_request(), ssl_request()],
    ] {
        let mut stream = relay.open_secure().await;
        for request in requests {
            send(&mut stream, &request).await;
            let mut answer = [0u8; 1];
            timeout(
                STEP,
                tokio::io::AsyncReadExt::read_exact(&mut stream, &mut answer),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(&answer, b"N");
        }
        // The next message is read as the first message: a database that is not permitted.
        send(
            &mut stream,
            &startup_message(&[("user", "u"), ("database", "secret")]),
        )
        .await;
        assert_eq!(read_error_code(&mut stream).await, "3D000");
    }
}

#[tokio::test(start_paused = true)]
async fn a_database_that_is_not_permitted_gets_3d000() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay
        .connect_pg(&engine_config("postgres"))
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&error), "3D000");
}

#[tokio::test(start_paused = true)]
async fn a_replication_parameter_gets_0a000() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    for value in ["database", "true", "false"] {
        let mut stream = relay.open_secure().await;
        send(
            &mut stream,
            &startup_message(&[("user", "u"), ("database", "app"), ("replication", value)]),
        )
        .await;
        assert_eq!(read_error_code(&mut stream).await, "0A000");
        timeout(STEP, wait_closed(&mut stream)).await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_with_no_free_session_gets_53300() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", 1);
    config.rules.max_sessions = 0;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "53300");
}

#[tokio::test(start_paused = true)]
async fn the_handshake_and_the_first_message_must_arrive_in_10_seconds() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    // No handshake.
    let mut raw = relay.open_raw().await;
    assert!(
        timeout(Duration::from_millis(9_900), wait_closed(&mut raw))
            .await
            .is_err(),
        "the agent closes the stream before 10 seconds"
    );
    timeout(Duration::from_millis(200), wait_closed(&mut raw))
        .await
        .expect("the agent closes the stream after 10 seconds");

    // A handshake, but no message.
    let mut stream = relay.open_secure().await;
    assert!(
        timeout(Duration::from_millis(9_900), wait_closed(&mut stream))
            .await
            .is_err(),
        "the agent closes the stream before 10 seconds"
    );
    timeout(Duration::from_millis(200), wait_closed(&mut stream))
        .await
        .expect("the agent closes the stream after 10 seconds");

    // An `SSLRequest`, but no next message.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &ssl_request()).await;
    assert!(
        timeout(Duration::from_millis(9_900), wait_closed(&mut stream))
            .await
            .is_err(),
        "the agent closes the stream before 10 seconds"
    );
    timeout(Duration::from_millis(200), wait_closed(&mut stream))
        .await
        .expect("the agent closes the stream after 10 seconds");
}

#[tokio::test(start_paused = true)]
async fn the_login_must_finish_in_30_seconds() {
    // A server that accepts TCP connections and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();

    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let mut stream = relay.open_secure().await;
    send(
        &mut stream,
        &startup_message(&[("user", "u"), ("database", "app")]),
    )
    .await;
    assert!(
        timeout(Duration::from_secs(29), wait_closed(&mut stream))
            .await
            .is_err(),
        "the agent closes the stream before 30 seconds"
    );
    timeout(Duration::from_secs(2), wait_closed(&mut stream))
        .await
        .expect("the agent closes the stream after 30 seconds");
    drop(silent);
}

#[tokio::test(start_paused = true)]
async fn the_agent_closes_each_stream_above_32_that_are_not_yet_sessions() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let mut pending = Vec::new();
    for _ in 0..32 {
        pending.push(relay.open_raw().await);
    }
    let mut extra = relay.open_raw().await;
    timeout(Duration::from_secs(1), wait_closed(&mut extra))
        .await
        .expect("the agent closes the 33rd stream at once");

    // The first 32 streams are still open.
    let first = pending.remove(0);
    let mut stream = timeout(
        STEP,
        SecureStream::connect(Box::new(first), &relay.key, &relay.agent_id),
    )
    .await
    .unwrap()
    .expect("the first stream is still open");
    send(&mut stream, &[0, 0, 0, 8, 0, 0, 0, 1]).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
    timeout(STEP, wait_closed(&mut stream)).await.unwrap();

    // The first stream is closed now, so one more stream can start.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &[0, 0, 0, 8, 0, 0, 0, 1]).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
}

#[tokio::test(start_paused = true)]
async fn the_limit_of_32_streams_is_shared_by_all_connections() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", 1);
    config.connections = 2;
    let _agent = start_agent(config, transport);
    let a = accept_agent(&mut listener, &token).await;
    let b = accept_agent(&mut listener, &token).await;

    let mut pending = Vec::new();
    for _ in 0..32 {
        pending.push(a.open_raw().await);
    }
    let mut extra = b.open_raw().await;
    timeout(Duration::from_secs(1), wait_closed(&mut extra))
        .await
        .expect("the agent closes the 33rd stream at once");
}

#[tokio::test]
async fn an_unreachable_postgres_gets_08001() {
    // A port with no server.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "08001");
}

/// The engine gives each agent 10 seconds. So the agent must answer before that time.
#[tokio::test]
async fn a_postgres_that_does_not_answer_gets_08001_after_5_seconds() {
    // A server that accepts the connection, then never answers the `SSLRequest`.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((socket, _)) = server.accept().await {
            sockets.push(socket);
        }
    });
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Require;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let start = std::time::Instant::now();
    let error = timeout(
        Duration::from_secs(20),
        relay.connect_pg(&engine_config("app")),
    )
    .await
    .expect("the agent answers in time")
    .unwrap_err();
    let waited = start.elapsed();
    assert_eq!(sqlstate(&error), "08001");
    assert!(
        (Duration::from_secs(5)..Duration::from_secs(9)).contains(&waited),
        "the agent answered after {waited:?}"
    );
}

/// The engine tries the next agent on this code (section 9 of the design).
#[tokio::test]
async fn a_postgres_connection_that_fails_during_the_login_gets_08006() {
    use tokio::io::AsyncReadExt;

    // A server that reads the `StartupMessage`, then closes the connection.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = server.accept().await else {
                return;
            };
            let len = socket.read_u32().await.unwrap() as usize;
            let mut body = vec![0u8; len - 4];
            socket.read_exact(&mut body).await.unwrap();
        }
    });
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "08006");
}

#[tokio::test]
async fn sslmode_prefer_uses_plain_text_when_the_server_answers_n() {
    let port = fake_postgres(None).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Prefer;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    // The fake server answers the login with XX000, so the agent reached it in plain text.
    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "XX000");
}

#[tokio::test]
async fn sslmode_require_refuses_a_server_with_no_tls() {
    let port = fake_postgres(None).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Require;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "08001");
}

/// Makes a TLS acceptor with a new self-signed certificate for `127.0.0.1`.
fn self_signed_acceptor() -> (tokio_rustls::TlsAcceptor, String) {
    self_signed_acceptor_for("127.0.0.1")
}

/// Makes a TLS acceptor with a new self-signed certificate for the name `name`.
/// Returns the acceptor and the PEM text of the certificate.
fn self_signed_acceptor_for(name: &str) -> (tokio_rustls::TlsAcceptor, String) {
    let certified = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
    let cert = rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    (
        tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        certified.cert.pem(),
    )
}

#[tokio::test]
async fn sslmode_require_uses_tls_with_no_certificate_check() {
    let (acceptor, _pem) = self_signed_acceptor();
    let port = fake_postgres(Some(acceptor)).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Require;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "XX000");
}

#[tokio::test]
async fn sslmode_verify_full_accepts_a_certificate_from_sslrootcert() {
    let (acceptor, pem) = self_signed_acceptor();
    let dir = std::env::temp_dir().join(format!("ductkit-agent-test-{}", Token::generate().id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("root.pem");
    std::fs::write(&path, pem).unwrap();

    let port = fake_postgres(Some(acceptor)).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::VerifyFull;
    config.postgres.sslrootcert = Some(path);
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(sqlstate(&error), "XX000");
}

#[tokio::test]
async fn sslmode_verify_full_refuses_a_certificate_that_the_web_roots_do_not_trust() {
    let (acceptor, _pem) = self_signed_acceptor();
    let port = fake_postgres(Some(acceptor)).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::VerifyFull;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "08001");
}

/// Writes `pem` to a new file in a new temporary directory. Returns the directory and the file.
fn write_root(pem: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("ductkit-agent-test-{}", Token::generate().id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("root.pem");
    std::fs::write(&path, pem).unwrap();
    (dir, path)
}

#[tokio::test]
async fn sslmode_verify_full_refuses_a_trusted_certificate_for_a_different_host_name() {
    // `sslrootcert` trusts the certificate, but the certificate names only `localhost`.
    let (acceptor, pem) = self_signed_acceptor_for("localhost");
    let (dir, path) = write_root(&pem);

    let port = fake_postgres(Some(acceptor)).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::VerifyFull;
    config.postgres.sslrootcert = Some(path);
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(sqlstate(&error), "08001");
}

#[tokio::test]
async fn a_failed_login_releases_its_session() {
    // The fake server answers each login with an `ErrorResponse`, as for a wrong password.
    let port = fake_postgres(None).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Prefer;
    config.rules.max_sessions = 1;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    for _ in 0..3 {
        let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
        assert_eq!(
            sqlstate(&error),
            "XX000",
            "the failed login keeps its session"
        );
    }
}

/// The engine can close a stream during the login, for example when a different agent
/// gave the session first (section 9 of the design). The agent must not wait for the end
/// of the login to see this.
#[tokio::test]
async fn a_stream_that_the_engine_closes_during_the_login_releases_its_session() {
    use tokio::io::AsyncReadExt;
    use tokio::sync::mpsc;

    // A server that accepts each connection and never answers. It tells when a connection
    // opens and when the agent closes it.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let (opened, mut opens) = mpsc::unbounded_channel();
    let (closed, mut closes) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = server.accept().await {
            opened.send(()).ok();
            let closed = closed.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {}
                closed.send(()).ok();
            });
        }
    });
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.rules.max_sessions = 1;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;
    let startup = startup_message(&[("user", "u"), ("database", "app")]);

    // The login is in progress: the agent has a connection to the server.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &startup).await;
    timeout(Duration::from_secs(5), opens.recv())
        .await
        .expect("the agent connects to the server");

    // The engine closes the stream. The agent closes its connection to the server at once,
    // not after the 30 seconds of the login.
    drop(stream);
    timeout(Duration::from_secs(5), closes.recv())
        .await
        .expect("the agent closes its connection to the server");

    // The only session of the agent is free again: a new login reaches the server.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &startup).await;
    timeout(Duration::from_secs(5), opens.recv())
        .await
        .expect("the agent starts a new login");
}

/// The agent watches the engine side during the login. Bytes that the engine sends in
/// that time must still reach the server, after the login.
#[tokio::test]
async fn bytes_that_the_engine_sends_during_the_login_reach_the_server() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A query that is longer than one read of the agent, to check the order of the bytes.
    let text = format!("SELECT '{}'", "0123456789".repeat(100));
    let mut query = vec![b'Q'];
    query.extend_from_slice(&((text.len() + 5) as u32).to_be_bytes());
    query.extend_from_slice(text.as_bytes());
    query.push(0);
    let expected = query.clone();
    // A server that reads the `StartupMessage`, waits, logs in, then reads one query.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let (received, mut queries) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (mut socket, _) = server.accept().await.unwrap();
        let len = socket.read_u32().await.unwrap() as usize;
        let mut body = vec![0u8; len - 4];
        socket.read_exact(&mut body).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        // `AuthenticationOk` and `ReadyForQuery`.
        socket
            .write_all(b"R\x00\x00\x00\x08\x00\x00\x00\x00Z\x00\x00\x00\x05I")
            .await
            .unwrap();
        let mut got = vec![0u8; query.len()];
        socket.read_exact(&mut got).await.unwrap();
        received.send(got).ok();
        // Keep the connection open until the test ends.
        let _ = socket.read_u8().await;
    });
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    // The engine sends the query at once, before the login ends.
    let mut stream = relay.open_secure().await;
    send(
        &mut stream,
        &startup_message(&[("user", "u"), ("database", "app")]),
    )
    .await;
    send(&mut stream, &expected).await;

    let got = timeout(Duration::from_secs(5), queries.recv())
        .await
        .expect("the server gets the query")
        .unwrap();
    assert_eq!(got, expected);
    // The login reached the engine also.
    let (kind, _) = timeout(Duration::from_secs(5), read_message(&mut stream))
        .await
        .expect("the engine gets the answer of the login");
    assert_eq!(kind, b'R');
}

// The run-time parameters of the engine and the rules of the agent (section 8.3).

/// Starts an agent on a fake login server with `rules`, and returns the relay and the
/// receiver of the startup messages that reach the server.
async fn agent_with_rules(
    set: &[(&str, &str)],
    allowed: &[&str],
) -> (
    RunningAgent,
    TestRelay,
    tokio::sync::mpsc::UnboundedReceiver<Startup>,
) {
    let token = Token::generate();
    let (port, _cancels, startups) = recording_login_server().await;
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.rules.parameters = set
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    config.rules.allowed_parameters = allowed.iter().map(|name| name.to_string()).collect();
    let agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;
    (agent, relay, startups)
}

/// Returns the parameters of a startup message as a sorted list, for a comparison.
fn sorted(startup: Startup) -> Vec<(String, String)> {
    let mut startup = startup;
    startup.sort();
    startup
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut list: Vec<_> = list
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    list.sort();
    list
}

#[tokio::test]
async fn a_parameter_that_the_rules_do_not_allow_gets_42501() {
    let (_agent, relay, mut startups) = agent_with_rules(&[], &["search_path"]).await;
    for params in [
        vec![
            ("user", "u"),
            ("database", "app"),
            ("options", "-c statement_timeout=0"),
        ],
        vec![
            ("user", "u"),
            ("database", "app"),
            ("options", "--statement_timeout=0"),
        ],
        vec![
            ("user", "u"),
            ("database", "app"),
            ("statement_timeout", "0"),
        ],
        // Postgres reads `-` in a name as `_`, and the names are not case sensitive.
        vec![
            ("user", "u"),
            ("database", "app"),
            ("options", "-c Statement-Timeout=0"),
        ],
        vec![
            ("user", "u"),
            ("database", "app"),
            (
                "options",
                "-c search_path=x -c default_transaction_read_only=off",
            ),
        ],
        vec![("user", "u"), ("database", "app"), ("_pq_.anything", "1")],
    ] {
        assert_eq!(login_result(&relay, &params).await, "42501", "{params:?}");
    }
    // The agent refuses before it connects to Postgres.
    assert!(startups.try_recv().is_err());
}

#[tokio::test]
async fn options_with_another_switch_get_42501_and_bad_options_get_22023() {
    let (_agent, relay, mut startups) = agent_with_rules(&[], &["search_path"]).await;
    for (options, code) in [
        ("-e", "42501"),
        ("-B 100", "42501"),
        ("search_path=x", "42501"),
        ("-c", "22023"),
        ("-c search_path", "22023"),
        ("--search_path", "22023"),
        ("-c =x", "22023"),
    ] {
        let params = [("user", "u"), ("database", "app"), ("options", options)];
        assert_eq!(login_result(&relay, &params).await, code, "{options:?}");
    }
    assert!(startups.try_recv().is_err());
}

#[tokio::test]
async fn allowed_parameters_reach_postgres_as_separate_parameters() {
    let (_agent, relay, mut startups) =
        agent_with_rules(&[], &["search_path", "statement_timeout"]).await;
    let params = [
        ("user", "u"),
        ("database", "app"),
        ("client_encoding", "UTF8"),
        ("application_name", "ductkit sync"),
        (
            "options",
            "  -c statement_timeout=5s   -csearch_path=\"a\\ b\",\\\\c,\\\te ",
        ),
    ];
    assert_eq!(login_result(&relay, &params).await, "ok");
    let startup = timeout(STEP, startups.recv()).await.unwrap().unwrap();
    // The configured user comes first, then the database.
    assert_eq!(startup[0], ("user".to_string(), "scram_user".to_string()));
    assert_eq!(startup[1], ("database".to_string(), "app".to_string()));
    assert_eq!(
        sorted(startup),
        pairs(&[
            ("user", "scram_user"),
            ("database", "app"),
            ("client_encoding", "UTF8"),
            ("application_name", "ductkit sync"),
            ("statement_timeout", "5s"),
            ("search_path", "\"a b\",\\c,\te"),
        ])
    );
}

#[tokio::test]
async fn the_rules_override_each_value_of_the_engine() {
    let (_agent, relay, mut startups) = agent_with_rules(
        &[
            ("statement_timeout", "30s"),
            ("default_transaction_read_only", "on"),
            ("application_name", "set by the agent"),
        ],
        &["search_path"],
    )
    .await;
    // The engine sets each parameter of the rules, in each form. A backslash at the end of
    // `options` does not hide a value of the agent.
    let params = [
        ("user", "u"),
        ("database", "app"),
        ("application_name", "ductkit"),
        ("statement_timeout", "0"),
        (
            "options",
            "-c STATEMENT-timeout=0 --default_transaction_read_only=off -c search_path=x\\",
        ),
        ("Default_Transaction_Read_Only", "off"),
    ];
    assert_eq!(login_result(&relay, &params).await, "ok");
    let startup = timeout(STEP, startups.recv()).await.unwrap().unwrap();
    assert_eq!(
        sorted(startup),
        pairs(&[
            ("user", "scram_user"),
            ("database", "app"),
            ("application_name", "set by the agent"),
            ("statement_timeout", "30s"),
            ("default_transaction_read_only", "on"),
            ("search_path", "x"),
        ])
    );
}

#[tokio::test]
async fn the_rules_set_their_parameters_when_the_engine_sends_none() {
    let (_agent, relay, mut startups) =
        agent_with_rules(&[("lock_timeout", "5s"), ("ductkit.mode", "a b")], &[]).await;
    assert_eq!(
        login_result(&relay, &[("user", "u"), ("database", "app")]).await,
        "ok"
    );
    let startup = timeout(STEP, startups.recv()).await.unwrap().unwrap();
    assert_eq!(
        sorted(startup),
        pairs(&[
            ("user", "scram_user"),
            ("database", "app"),
            ("lock_timeout", "5s"),
            ("ductkit.mode", "a b"),
        ])
    );
}

#[tokio::test]
async fn the_names_of_the_login_in_another_case_are_parameters_that_need_permission() {
    let (_agent, relay, mut startups) = agent_with_rules(&[], &["search_path"]).await;
    for (name, value) in [
        ("Options", "-c search_path=x"),
        ("USER", "x"),
        ("Database", "app"),
        ("Replication", "true"),
    ] {
        let params = [("user", "u"), ("database", "app"), (name, value)];
        assert_eq!(login_result(&relay, &params).await, "42501", "{name}");
    }
    assert!(startups.try_recv().is_err());
}

#[tokio::test]
async fn two_options_parameters_get_22023() {
    let (_agent, relay, mut startups) = agent_with_rules(&[], &["search_path"]).await;
    let params = [
        ("user", "u"),
        ("database", "app"),
        ("options", "-c search_path=x"),
        ("options", "-c search_path=y"),
    ];
    assert_eq!(login_result(&relay, &params).await, "22023");
    assert!(startups.try_recv().is_err());
}

#[tokio::test]
async fn a_refusal_does_not_show_a_value_or_a_name_that_is_not_valid() {
    let (_agent, relay, _startups) = agent_with_rules(&[], &[]).await;
    let long = format!("{}=1", "a".repeat(65));
    for options in [
        "-c search_path secret",
        "-c bad\\\nname=secret",
        "-c search_path=secret",
        long.as_str(),
    ] {
        let params = [("user", "u"), ("database", "app"), ("options", options)];
        let (code, text) = login_answer(&relay, &params).await;
        assert_ne!(code, "ok", "{options:?}");
        assert!(!text.contains("secret"), "{options:?}: {text}");
        assert!(!text.contains('\n'), "{options:?}: {text}");
        assert!(!text.contains(&"a".repeat(65)), "{options:?}: {text}");
    }
    // A valid name is shown, so the operator knows which parameter to permit.
    let params = [
        ("user", "u"),
        ("database", "app"),
        ("options", "-c search_path=x"),
    ];
    let (code, text) = login_answer(&relay, &params).await;
    assert_eq!(code, "42501");
    assert!(
        text.contains("the agent does not permit the parameter \"search_path\""),
        "{text}"
    );
}

/// The engine can use another name for the same parameter, for example `vacuum_mem` for
/// `maintenance_work_mem`. Postgres applies the parameters in their order, so the values
/// of the rules come last.
#[tokio::test]
async fn the_values_of_the_rules_come_last() {
    let (_agent, relay, mut startups) = agent_with_rules(
        &[("maintenance_work_mem", "64MB")],
        &["vacuum_mem", "a_first"],
    )
    .await;
    let params = [
        ("user", "u"),
        ("database", "app"),
        ("vacuum_mem", "1GB"),
        ("a_first", "1"),
    ];
    assert_eq!(login_result(&relay, &params).await, "ok");
    let startup = timeout(STEP, startups.recv()).await.unwrap().unwrap();
    assert_eq!(
        startup.last().unwrap(),
        &("maintenance_work_mem".to_string(), "64MB".to_string())
    );
    assert_eq!(startup.len(), 5);
}

/// A host can give the rules in code, with no check of `from_toml`. The agent reads their
/// names with no case.
#[tokio::test]
async fn the_rules_of_a_host_are_not_case_sensitive() {
    let (_agent, relay, mut startups) =
        agent_with_rules(&[("Statement_Timeout", "30s")], &["Search_Path"]).await;
    let params = [
        ("user", "u"),
        ("database", "app"),
        ("options", "-c statement_timeout=0 -c search_path=x"),
    ];
    assert_eq!(login_result(&relay, &params).await, "ok");
    let startup = timeout(STEP, startups.recv()).await.unwrap().unwrap();
    assert_eq!(
        sorted(startup),
        pairs(&[
            ("user", "scram_user"),
            ("database", "app"),
            ("search_path", "x"),
            ("statement_timeout", "30s"),
        ])
    );
}

/// The agent refuses each login if the rules of a host are not valid.
#[tokio::test]
async fn rules_of_a_host_that_are_not_valid_refuse_each_login_with_f0000() {
    for (set, allowed) in [
        (vec![("options", "-e")], vec![]),
        (vec![("a", "1"), ("A", "2")], vec![]),
        (vec![], vec!["_pq_.x"]),
    ] {
        let (_agent, relay, mut startups) = agent_with_rules(&set, &allowed).await;
        let params = [("user", "u"), ("database", "app")];
        let (code, text) = login_answer(&relay, &params).await;
        assert_eq!(code, "F0000", "{set:?} {allowed:?}");
        assert!(
            text.contains("the rules of the agent are not valid"),
            "{text}"
        );
        assert!(startups.try_recv().is_err());
    }
}

#[tokio::test]
async fn options_are_split_as_postgres_splits_them() {
    let (_agent, relay, mut startups) = agent_with_rules(&[], &["search_path"]).await;
    for (options, value) in [
        ("\x0B-c\x0Csearch_path=a\\\x0Bb\r", "a\x0Bb"),
        ("-c search_path=a\\ ", "a "),
        ("-c search_path=a\\", "a"),
        ("-c search_path=", ""),
        ("-csearch_path=a=b", "a=b"),
    ] {
        let params = [("user", "u"), ("database", "app"), ("options", options)];
        assert_eq!(login_result(&relay, &params).await, "ok", "{options:?}");
        let startup = timeout(STEP, startups.recv()).await.unwrap().unwrap();
        assert_eq!(
            startup.last().unwrap(),
            &("search_path".to_string(), value.to_string()),
            "{options:?}"
        );
    }
    let params = [("user", "u"), ("database", "app"), ("options", "--")];
    assert_eq!(login_result(&relay, &params).await, "22023");
}
